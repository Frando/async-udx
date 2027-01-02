use futures::{Future, FutureExt};
use std::any::Any;
use std::collections::HashMap;
use std::collections::{BTreeMap, VecDeque};
use std::fmt::{self, Debug};
use std::io;
use std::net::SocketAddr;
use std::ops::Range;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll, Waker};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc::{
    UnboundedReceiver as Receiver, UnboundedSender as Sender, WeakUnboundedSender as WeakSender,
};
use tokio::sync::oneshot;
use tokio::time::Sleep;
use tracing::{debug, trace, warn};

use crate::EventOutgoing;
use crate::constants::{
    SELECTIVE_ACK_SIZE, UDX_CLOCK_GRANULARITY_MS, UDX_HEADER_DATA, UDX_HEADER_DATA_OR_END,
    UDX_HEADER_DESTROY, UDX_HEADER_END, UDX_HEADER_SACK, UDX_MAX_DATA_SIZE, UDX_MAX_SACKS,
    UDX_MAX_TRANSMITS, UDX_MTU,
};
use crate::error::UdxError;
use crate::mutex::{Mutex, MutexGuard};
use crate::packet::{Header, IncomingPacket, Packet, PacketRef, PacketSet, read_u32_le};
use crate::socket::{EventIncoming, FirstPacket, UdxSocket, UdxSocketId, UdxSocketInner};
use crate::udp::UdpState;

/// Initial slow-start threshold. Lowered to half the data in flight on every loss.
const INITIAL_SSTHRESH: usize = 0xffff;
const MAX_SEGMENTS: usize = 10;
/// How many packets sent after another must arrive before that one is taken as lost, and not just
/// overtaken (TCP's fast retransmit threshold). A peer that sends no selective acks shows it by
/// repeating its ack this many times.
const LATER_ARRIVALS_THAT_MEAN_LOSS: usize = 3;
/// Shortest wait for an ack before a loss probe.
const MIN_LOSS_PROBE_TIMEOUT: Duration = Duration::from_millis(10);
// const MAX_SEGMENTS: usize = 1;

#[derive(Debug, Default, Clone)]
pub struct StreamStats {
    pub tx_packets: usize,
    pub tx_bytes: usize,
    pub rx_bytes: usize,
    pub rx_packets: usize,
    pub inflight_packets: usize,
    pub inflight_bytes: usize,
}

pub struct StreamDriver(UdxStream);

impl Future for StreamDriver {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut stream = self.0.lock("UdxStream::poll_drive");
        if stream.drive_waker.is_some() {
            stream.drive_waker = None;
        }

        let should_continue = match stream.poll_drive(cx) {
            Ok(should_continue) => should_continue,
            Err(err) => {
                stream.fail(err);
                true
            }
        };

        // Checked after driving, so a stream that has just sent its last packet, or had its
        // last one acked, ends now instead of at its next timer.
        if stream.is_done() {
            if let Some(tx) = stream.on_close.take() {
                tx.send(()).ok();
            }
            for socket in stream.earlier_sockets.iter().chain([&stream.send_tx]) {
                let _ = socket.send(EventOutgoing::StreamDropped(stream.local_id));
            }
            let kept = stream.kept_until_closed.take();
            // Outside the lock, as it can do anything when dropped.
            drop(stream);
            drop(kept);
            return Poll::Ready(());
        }

        if should_continue {
            drop(stream);
            cx.waker().wake_by_ref();
        } else {
            stream.drive_waker = Some(cx.waker().clone());
        }

        Poll::Pending
    }
}

#[derive(Clone)]
pub struct UdxStream(Arc<Mutex<UdxStreamInner>>);

impl UdxStream {
    pub(crate) fn connect(
        recv_tx: WeakSender<EventIncoming>,
        recv_rx: Receiver<EventIncoming>,
        socket: &UdxSocketInner,
        dest: SocketAddr,
        remote_id: u32,
        local_id: u32,
    ) -> Self {
        let rto = Duration::from_millis(1000);
        let stream = UdxStreamInner {
            recv_tx,
            recv_rx,
            socket_id: socket.id,
            first_packet_on_another_path: FirstArrival::Awaited(None),
            first_packet_on_this_path: FirstArrival::Awaited(None),
            earlier_sockets: Vec::new(),
            remote_id,
            local_id,
            seq: 0,
            ack: 0,
            seq_flushed: 0,
            inflight: 0,
            cwnd: 2 * UDX_MTU,
            ssthresh: INITIAL_SSTHRESH,
            duplicate_acks: 0,
            fast_recovery_until: None,
            remote_acked: 0,
            read_cursor: 0,
            srtt: Duration::ZERO,
            rttvar: Duration::ZERO,
            rto_timeout: Box::pin(tokio::time::sleep(rto)),
            rto,
            loss_probe_timeout: Box::pin(tokio::time::sleep(rto)),
            loss_probes_without_progress: 0,
            has_rtt_sample: false,
            send_tx: socket.send_tx.clone(),
            send_queue: VecDeque::new(),
            outgoing: HashMap::new(),
            incoming: BTreeMap::new(),
            transmission_count: 0,
            latest_arrived_transmission: 0,
            remote_addr: dest,
            read_waker: None,
            write_waker: None,
            drive_waker: None,
            lifecycle: Lifecycle::Open,
            on_close: None,
            stats: Default::default(),
            remote_end: None,
            kept_until_closed: None,
            udp_state: socket.udp_state.clone(),
            on_firewall: None,
            // out_of_order: 0,
        };
        let stream = UdxStream(Arc::new(Mutex::new(stream)));
        let driver = StreamDriver(stream.clone());
        tokio::task::spawn(driver);
        stream
    }

    /// Move the stream to another path: from now on it sends from `socket`, to stream `remote_id` at
    /// `dest`. libudx's `udx_stream_change_remote`, with which a connection made through a relay
    /// goes on directly once the peers have reached each other.
    ///
    /// Nothing is lost or reordered. What was sent the old way and not acked is sent again the new
    /// way if it does not arrive, so the old path may end at any time. The remote still has to move
    /// too, as it goes on sending to where it did, and hears of the move at once. Until it has moved,
    /// which [`Self::poll_first_packet_on_this_path`] tells, its packets are received on the sockets the
    /// stream used before, which stay open for as long as the stream.
    ///
    /// If the remote moves first, follow it soon. What it sends to a socket this stream has not used
    /// is lost until then, and the connection ends if that goes on for too long.
    ///
    /// Fails if the stream has ended, or if `socket` has another stream with the same local id.
    pub fn change_remote(
        &self,
        socket: &UdxSocket,
        dest: SocketAddr,
        remote_id: u32,
    ) -> io::Result<()> {
        // Always the socket's lock first: nothing locks a socket while holding a stream's.
        let mut socket = socket.0.lock("UdxStream::change_remote socket");
        let mut stream = self.lock("UdxStream::change_remote");
        if let Some(error) = stream.error() {
            return Err(error.clone().into());
        }
        let recv_tx = stream.recv_tx.upgrade().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the stream's socket is no longer running",
            )
        })?;
        socket.receive_for(stream.local_id, recv_tx)?;
        debug!(lid = stream.local_id, rid = stream.remote_id, from = %stream.remote_addr, to = %dest, to_rid = remote_id, "change remote");
        stream.move_to(&socket, dest, remote_id);
        // Otherwise the remote only hears of it once there is something to send.
        stream.send_state_packet();
        Ok(())
    }

    /// The first packet that came another way than this stream sends: from another address, or to
    /// another socket of the group ([`UdxSocket::share_streams_with`]). It means that the remote has
    /// moved, and [`Self::change_remote`] follows it. libudx gives JS the same through the stream's
    /// `firewall` hook.
    ///
    /// After a move, packets that were still on their way on the old path are reported too.
    ///
    /// An error if the stream has ended.
    pub fn poll_first_packet_on_another_path(
        &self,
        cx: &Context<'_>,
    ) -> Poll<io::Result<FirstPacket>> {
        let mut stream = self.lock("UdxStream::poll_first_packet_on_another_path");
        if let Some(error) = stream.error() {
            return Poll::Ready(Err(error.clone().into()));
        }
        stream.first_packet_on_another_path.poll(cx).map(Ok)
    }

    /// Ready once a packet has come the way this stream sends. After [`Self::change_remote`], that
    /// means that the remote has moved too, and that the old path is no longer needed.
    ///
    /// An error if the stream has ended.
    pub fn poll_first_packet_on_this_path(&self, cx: &Context<'_>) -> Poll<io::Result<()>> {
        let mut stream = self.lock("UdxStream::poll_first_packet_on_this_path");
        if let Some(error) = stream.error() {
            return Poll::Ready(Err(error.clone().into()));
        }
        stream.first_packet_on_this_path.poll(cx).map(Ok)
    }

    /// Close the stream, for every handle to it. The remote gets what was sent before, then the end. The
    /// future resolves once the remote has acked it all and has ended too, or is given up on. One that
    /// does not end is told that the stream was destroyed.
    pub fn close(&self) -> impl Future<Output = ()> {
        let mut stream = self.lock("UdxStream::close");
        stream.terminate(UdxError::close_graceful());
        let (tx, rx) = oneshot::channel();
        stream.on_close = Some(tx);
        drop(stream);

        rx.map(|_r| ())
    }

    /// Keep `kept` until the stream has finished closing, which goes on after every handle to it is
    /// dropped. For what the stream's packets need to get through, such as a connection to a relay.
    pub fn keep_until_closed(&self, kept: impl Any + Send) {
        self.lock("UdxStream::keep_until_closed").kept_until_closed = Some(Box::new(kept));
    }

    /// Whether the stream was closed, from either end, or failed.
    pub fn closed(&self) -> bool {
        self.lock("UdxStream::closed").error().is_some()
    }

    pub fn remote_addr(&self) -> SocketAddr {
        self.lock("UdxStream::remote_addr").remote_addr
    }

    pub fn stats(&self) -> StreamStats {
        (*self.lock("UdxStream::stats").stats()).clone()
    }

    pub(crate) fn lock(&self, reason: &'static str) -> MutexGuard<'_, UdxStreamInner> {
        self.0.lock(reason)
    }
}

impl AsyncRead for UdxStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let mut inner = self.0.lock("UdxStream::poll_read");
        Pin::new(&mut *inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for UdxStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mut inner = self.0.lock("UdxStream::poll_write");
        Pin::new(&mut *inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }
}

/// The first packet to take some path, or whoever is waiting for it.
enum FirstArrival<T> {
    Awaited(Option<Waker>),
    Arrived(T),
}

impl<T: Copy> FirstArrival<T> {
    fn poll(&mut self, cx: &Context<'_>) -> Poll<T> {
        match self {
            Self::Awaited(waker) => {
                *waker = Some(cx.waker().clone());
                Poll::Pending
            }
            Self::Arrived(packet) => Poll::Ready(*packet),
        }
    }

    /// Only the first call counts.
    fn arrived(&mut self, packet: T) {
        if let Self::Awaited(waker) = self {
            let waker = waker.take();
            *self = Self::Arrived(packet);
            if let Some(waker) = waker {
                waker.wake();
            }
        }
    }

    /// Wait for another. Whoever is waiting already goes on waiting.
    fn start_over(&mut self) {
        if let Self::Arrived(_) = self {
            *self = Self::Awaited(None);
        }
    }

    fn take_waker(&mut self) -> Option<Waker> {
        match self {
            Self::Awaited(waker) => waker.take(),
            Self::Arrived(_) => None,
        }
    }
}

/// How far a stream is from its end. It only moves down this list.
enum Lifecycle {
    Open,
    /// Ended, by us or the remote. What we sent before still has to arrive, our END included, and the
    /// remote has to end too.
    Closing {
        /// Why it ended, for readers and writers.
        error: UdxError,
        /// Runs from when the remote has everything we sent, and only its own END is left.
        linger_timeout: Option<Pin<Box<Sleep>>>,
    },
    /// Given up, by us or the remote: nothing more is sent, or expected of it.
    Aborted {
        /// Why it ended. If it was closing before, why it closed.
        error: UdxError,
    },
}

pub(crate) struct UdxStreamInner {
    /// To the socket it sends from.
    send_tx: Sender<EventOutgoing>,
    socket_id: UdxSocketId,
    /// Since it last moved, if it did. See [`UdxStream::poll_first_packet_on_another_path`].
    first_packet_on_another_path: FirstArrival<FirstPacket>,
    /// From where we send to, on the socket we send from, since it last moved. See
    /// [`UdxStream::poll_first_packet_on_this_path`].
    first_packet_on_this_path: FirstArrival<()>,
    /// To the sockets it sent from before [`UdxStream::change_remote`], which still receive for it.
    earlier_sockets: Vec<Sender<EventOutgoing>>,
    /// For another socket to receive with. Weak, so that `recv_rx` ends with the sockets.
    recv_tx: WeakSender<EventIncoming>,
    recv_rx: Receiver<EventIncoming>,

    incoming: BTreeMap<u32, IncomingPacket>,
    outgoing: HashMap<u32, Arc<Packet>>,
    send_queue: VecDeque<PacketRef>,
    /// Data packets queued to be sent so far, counting those sent again.
    transmission_count: usize,
    /// The highest [`Packet::last_transmission`] known to have arrived.
    latest_arrived_transmission: usize,

    remote_id: u32,
    local_id: u32,
    remote_addr: SocketAddr,

    seq: u32,          // highest seq we created and tried to send
    seq_flushed: u32,  // highest seq we flushed to the socket send queue
    ack: u32,          // highest ack we sent out
    remote_acked: u32, // highest ack we received from the remote
    inflight: usize,   // amount of bytes that are sent but not acked
    cwnd: usize,
    /// Slow start below this window, congestion avoidance above it.
    ssthresh: usize,
    /// Pure acks in a row that repeated `remote_acked` while data was outstanding.
    duplicate_acks: usize,
    /// Set by a fast retransmit to the highest seq sent at that moment: until the remote acks
    /// past it, an ack that advances but stops short means the next packet was lost too.
    fast_recovery_until: Option<u32>,
    rto: Duration,
    rto_timeout: Pin<Box<Sleep>>,
    /// Fires when outstanding data has gone unacked for a couple of round trips: the first
    /// unacked packet (or its retransmission) was probably lost with nothing sent after it to
    /// produce duplicate acks. See [`UdxStreamInner::poll_loss_probe`].
    loss_probe_timeout: Pin<Box<Sleep>>,
    /// Loss probes since the last ack that advanced. Each doubles the next probe's wait.
    loss_probes_without_progress: u32,
    /// Whether `srtt` holds a measurement. Not `srtt != 0`: send times have millisecond
    /// resolution, so on loopback or a LAN every round trip measures 0.
    has_rtt_sample: bool,
    rttvar: Duration,
    srtt: Duration,

    // out_of_order: usize,
    read_cursor: u32,

    read_waker: Option<Waker>,
    write_waker: Option<Waker>,
    drive_waker: Option<Waker>,

    lifecycle: Lifecycle,

    on_close: Option<oneshot::Sender<()>>,
    on_firewall: Option<Box<dyn (Fn(SocketAddr) -> bool) + Send>>,

    stats: StreamStats,
    /// The sequence number of the remote's END, once it arrived.
    remote_end: Option<u32>,
    /// See [`UdxStream::keep_until_closed`].
    kept_until_closed: Option<Box<dyn Any + Send>>,

    udp_state: Arc<UdpState>,
}

impl Debug for UdxStreamInner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UdxStreamInner")
            .field("remote_id", &self.remote_id)
            .field("local_id", &self.local_id)
            .field("seq", &self.seq)
            .field("seq_flushed", &self.seq_flushed)
            .field("ack", &self.ack)
            .field("remote_acked", &self.remote_acked)
            .field("inflight", &self.inflight)
            .field("cwnd", &self.cwnd)
            .field("rto", &self.rto)
            .finish()
    }
}

// enum CloseReason {
//     Manual,
//     Dropped,
// }

impl Drop for UdxStream {
    fn drop(&mut self) {
        // Only the driver is left, shutdown.
        if Arc::strong_count(&self.0) <= 2 {
            self.0
                .lock("UdxStream::drop")
                .terminate(UdxError::close_graceful());
        }
    }
}

impl UdxStreamInner {
    fn create_header(&self, typ: u32) -> Header {
        Header {
            stream_id: self.remote_id,
            typ,
            seq: self.seq,
            ack: self.ack,
            data_offset: 0,
            recv_win: u32::MAX,
        }
    }

    fn create_packet(&self, typ: u32, body: &[u8]) -> Packet {
        let header = self.create_header(typ);
        let dest = self.remote_addr;
        Packet::new(dest, header, body)
    }

    /// Send everything from now on with `socket`, to stream `remote_id` at `dest`.
    fn move_to(&mut self, socket: &UdxSocketInner, dest: SocketAddr, remote_id: u32) {
        self.earlier_sockets
            .retain(|earlier| !earlier.same_channel(&socket.send_tx));
        let previous = std::mem::replace(&mut self.send_tx, socket.send_tx.clone());
        if !previous.same_channel(&self.send_tx) {
            self.earlier_sockets.push(previous);
        }
        self.socket_id = socket.id;
        self.first_packet_on_another_path.start_over();
        self.first_packet_on_this_path.start_over();
        self.udp_state = socket.udp_state.clone();
        self.remote_addr = dest;
        self.remote_id = remote_id;

        // Packets are encoded when created, with the id of the stream they are for.
        for packet in self.outgoing.values_mut() {
            *packet = Arc::new(packet.readdressed(dest, remote_id));
        }
        self.send_queue = std::mem::take(&mut self.send_queue)
            .into_iter()
            .filter_map(|packet| match packet {
                PacketRef::Owned(packet) => {
                    Some(PacketRef::Owned(packet.readdressed(dest, remote_id)))
                }
                // Not there if it was acked while it waited.
                PacketRef::Shared(packet) => self
                    .outgoing
                    .get(&packet.seq())
                    .cloned()
                    .map(PacketRef::Shared),
            })
            .collect();
    }

    // fn close(&mut self, reason: CloseReason) {}

    /// Why the stream ended, if it has.
    fn error(&self) -> Option<&UdxError> {
        match &self.lifecycle {
            Lifecycle::Open => None,
            Lifecycle::Closing { error, .. } | Lifecycle::Aborted { error } => Some(error),
        }
    }

    /// End the stream with `error`, telling the remote with an END after everything sent so far. Only
    /// the first call counts: the first error is why the stream ended, and readers and writers should
    /// see that, not a later one such as the driver's own handle being dropped.
    fn terminate(&mut self, error: impl Into<UdxError>) {
        let Lifecycle::Open = self.lifecycle else {
            return;
        };
        self.lifecycle = Lifecycle::Closing {
            error: error.into(),
            linger_timeout: None,
        };
        self.send_sequenced_packet(UDX_HEADER_END, &[]);
        self.wake_all();
    }

    /// End the stream on a failure it cannot recover from, such as its retransmits running out, and
    /// tell the remote, once, to do so too.
    fn fail(&mut self, error: impl Into<UdxError>) {
        if let Lifecycle::Aborted { .. } = self.lifecycle {
            // Telling it failed as well.
            self.send_queue.clear();
            return;
        }
        self.abort(error);
        let packet = self.create_packet(UDX_HEADER_DESTROY, &[]);
        self.send_queue.push_back(PacketRef::Owned(packet));
    }

    /// End the stream at once. What is unacked will never be delivered, so it is dropped.
    fn abort(&mut self, error: impl Into<UdxError>) {
        let first_error = self.error().cloned().unwrap_or_else(|| error.into());
        self.lifecycle = Lifecycle::Aborted { error: first_error };
        self.outgoing.clear();
        self.send_queue.clear();
        self.inflight = 0;
        self.wake_all();
    }

    fn wake_all(&mut self) {
        let wakers = [
            self.read_waker.take(),
            self.write_waker.take(),
            self.first_packet_on_another_path.take_waker(),
            self.first_packet_on_this_path.take_waker(),
        ];
        for waker in wakers.into_iter().flatten() {
            waker.wake();
        }
        self.wake_driver();
    }

    /// Whether the remote's END has arrived, and everything before it.
    fn remote_ended(&self) -> bool {
        self.remote_end.is_some_and(|end| self.ack > end)
    }

    /// Whether the stream has ended and owes the remote nothing more: it has what we sent, END
    /// included, and we have acked its END. Gone before that, the remote would be left waiting for an
    /// ack until it times out.
    fn is_done(&self) -> bool {
        let owes_nothing = match self.lifecycle {
            Lifecycle::Open => false,
            Lifecycle::Closing { .. } => self.outgoing.is_empty() && self.remote_ended(),
            Lifecycle::Aborted { .. } => true,
        };
        owes_nothing && self.send_queue.is_empty()
    }

    /// Destroy the stream if the remote has our END but does not end too within a retransmit timeout,
    /// enough for it to answer. A JS application has to end its side itself, and may not, while we have
    /// no use for what it still sends.
    fn poll_linger(&mut self, cx: &mut Context<'_>) {
        let only_its_end_is_left = self.outgoing.is_empty() && !self.remote_ended();
        let Lifecycle::Closing { linger_timeout, .. } = &mut self.lifecycle else {
            return;
        };
        if !only_its_end_is_left {
            return;
        }
        let timeout = linger_timeout.get_or_insert_with(|| Box::pin(tokio::time::sleep(self.rto)));
        if timeout.as_mut().poll(cx).is_ready() {
            debug!(
                lid = self.local_id,
                "the remote did not end, destroying the stream"
            );
            self.fail(UdxError::close_graceful());
        }
    }

    fn poll_drive(&mut self, cx: &mut Context<'_>) -> io::Result<bool> {
        self.poll_incoming(cx)?;
        self.poll_loss_probe(cx)?;
        self.poll_check_timeouts(cx)?;
        self.poll_linger(cx);
        self.flush_waiting_packets();
        self.transmit_queued()?;
        Ok(false)
    }

    fn wake_driver(&mut self) {
        if let Some(waker) = self.drive_waker.take() {
            waker.wake();
        }
    }

    /// How long to wait for an ack before a loss probe: two smoothed round trips (at least
    /// [`MIN_LOSS_PROBE_TIMEOUT`]), doubled for each probe already sent without progress, and
    /// never longer than the retransmit timeout. Before any round trip has been measured, the
    /// retransmit timeout itself.
    fn loss_probe_wait(&self) -> Duration {
        if !self.has_rtt_sample {
            return self.rto;
        }
        let base = (2 * self.srtt).max(MIN_LOSS_PROBE_TIMEOUT);
        base.saturating_mul(1 << self.loss_probes_without_progress.min(16))
            .min(self.rto)
    }

    fn arm_loss_probe(&mut self) {
        trace!(
            lid = self.local_id,
            srtt = ?self.srtt,
            wait = ?self.loss_probe_wait(),
            "arm loss probe"
        );
        let deadline = tokio::time::Instant::now() + self.loss_probe_wait();
        self.loss_probe_timeout.as_mut().reset(deadline);
    }

    /// Retransmit the first unacked packet when nothing has been acked for
    /// [`Self::loss_probe_wait`] while data is outstanding. Fast retransmit needs later packets
    /// to arrive and produce duplicate acks; this covers losses with nothing after them: the
    /// last packets of a burst, or a lost retransmission while the window is full. Without it
    /// those wait for the retransmit timeout, at least a second (the tail loss probe of RFC
    /// 8985, aimed at the first unacked packet since acks here are cumulative).
    fn poll_loss_probe(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        if self.loss_probe_timeout.as_mut().poll(cx).is_pending() {
            return Ok(());
        }
        if self.remote_acked == self.seq {
            // Nothing outstanding; re-armed when data is next sent.
            return Ok(());
        }
        let seq = self.remote_acked;
        self.loss_probes_without_progress += 1;
        debug!(
            lid = self.local_id,
            rid = self.remote_id,
            seq,
            probes = self.loss_probes_without_progress,
            srtt = ?self.srtt,
            "loss probe: no ack for a while, retransmitting the first unacked packet"
        );
        self.send_again(seq)?;
        // Several packets in a row may be gone. In recovery, each ack the probe brings back
        // retransmits the next hole at once (see `handle_incoming_max_remote_ack`) instead of
        // waiting for another probe. The window is left alone, as in RFC 8985.
        if self.fast_recovery_until.is_none() {
            self.fast_recovery_until = Some(self.seq);
        }
        self.arm_loss_probe();
        // Register the re-armed timer with this task.
        let _ = self.loss_probe_timeout.as_mut().poll(cx);
        Ok(())
    }

    fn poll_check_timeouts(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        match self.rto_timeout.as_mut().poll(cx) {
            Poll::Pending => return Ok(()),
            Poll::Ready(_) => {}
        }
        if self.remote_acked == self.seq {
            return Ok(());
        }
        // schedule next timeout.
        let next = tokio::time::Instant::now()
            .checked_add(2 * self.rto)
            .unwrap();
        self.rto_timeout.as_mut().reset(next);
        // shrink the window
        let old_cwnd = self.cwnd;
        self.ssthresh = (self.inflight / 2).max(2 * UDX_MTU);
        self.cwnd = UDX_MTU.max(self.cwnd / 2);
        self.duplicate_acks = 0;
        self.fast_recovery_until = None;
        debug!(
            lid = self.local_id,
            rid = self.remote_id,
            "shrink cwnd from {} to {}, @seq {} @remote_acked {} @inflight {} @sql {}",
            old_cwnd,
            self.cwnd,
            self.seq,
            self.remote_acked,
            self.inflight,
            self.send_queue.len()
        );
        // Consider all packet losts - seems to be the simple consensus across different stream impls
        // which we like cause it is nice and simple to implement.
        for i in self.remote_acked..self.seq {
            if let Some(packet) = self.outgoing.get(&i) {
                if packet.waiting.load(Ordering::SeqCst) {
                    continue;
                }
                count_retransmit(packet)?;
                packet.waiting.store(true, Ordering::SeqCst);
                self.inflight -= packet.len();
            }
        }

        // self.flush_waiting_packets();
        Ok(())
    }

    // pub fn really_send_data_packet(&mut self, packet: PacketRef) -> bool {
    //     packet.waiting.store(false, Ordering::SeqCst);
    //     self.inflight += packet.len();
    //     self.send_queue.push_back(packet);
    //     true
    // }

    pub fn flush_waiting_packets(&mut self) {
        // queue retransmits and waiting packets.
        let mut queued_retransmits = 0;
        for i in self.remote_acked..self.seq {
            if let Some(packet) = self.outgoing.get(&i) {
                if !packet.waiting.load(Ordering::SeqCst) {
                    continue;
                }
                if self.inflight + packet.len() > self.cwnd {
                    break;
                }
                queued_retransmits += 1;
                packet.waiting.store(false, Ordering::SeqCst);
                self.inflight += packet.len();
                let packet = Arc::clone(packet);
                self.queue_data_packet(packet);
            }
        }
        if queued_retransmits > 0 {
            debug!(
                lid = self.local_id,
                rid = self.remote_id,
                "queue retransmits {} ({} to {}) rto {:?} cwnd {} inflight {} sql {}",
                queued_retransmits,
                self.remote_acked,
                self.seq,
                self.rto,
                self.cwnd,
                self.inflight,
                self.send_queue.len()
            );
        }
    }

    /// Hand what is queued to the socket, in batches of packets of one size.
    fn transmit_queued(&mut self) -> io::Result<()> {
        let max_segments = self.udp_state.max_gso_segments().min(MAX_SEGMENTS);
        let mut batch: Vec<PacketRef> = Vec::new();
        while let Some(packet) = self.send_queue.pop_front() {
            let fits = batch.len() < max_segments
                && batch
                    .first()
                    .is_none_or(|first| first.len() == packet.len());
            if !fits {
                self.transmit(std::mem::take(&mut batch))?;
            }
            batch.push(packet);
        }
        if batch.is_empty() {
            return Ok(());
        }
        self.transmit(batch)
    }

    /// Hand `packets`, all of one size, to the socket. Fails if the socket has: after
    /// [`UdxStream::change_remote`], `recv_rx` does not show that, as an earlier socket keeps it open.
    fn transmit(&self, packets: Vec<PacketRef>) -> io::Result<()> {
        let segment_size = packets[0].len();
        let packets = PacketSet::new(self.remote_addr, packets, segment_size);
        self.send_tx
            .send(EventOutgoing::Transmit(packets))
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "the stream's socket is no longer running",
                )
            })
    }

    fn poll_incoming(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        let mut remote_ack = 0;
        loop {
            let next_event = Pin::new(&mut self.recv_rx).poll_recv(cx);
            match next_event {
                Poll::Pending => break,
                Poll::Ready(None) => {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "Socket driver future was dropped",
                    ));
                }
                Poll::Ready(Some(event)) => match event {
                    EventIncoming::Packet(packet) => {
                        let ack = packet.ack();
                        if ack > self.seq {
                            warn!(
                                ack,
                                seq = self.seq,
                                "ignoring a packet that acks unsent data"
                            );
                            continue;
                        }
                        let highest_ack_so_far = self.remote_acked.max(remote_ack);
                        // The receiver acks every data packet with the next seq it expects, so
                        // acks that repeat while data is outstanding mean it got later packets
                        // but not that one. Only pure acks count: a data packet from the other
                        // direction just carries the current ack.
                        if !packet.has_type(UDX_HEADER_DATA_OR_END)
                            && ack == highest_ack_so_far
                            && highest_ack_so_far < self.seq
                        {
                            self.on_duplicate_ack(ack)?;
                        }
                        remote_ack = remote_ack.max(ack);
                        self.handle_incoming(packet);
                    }
                },
            }
        }
        self.handle_incoming_max_remote_ack(remote_ack)?;
        self.detect_lost_packets()
    }

    /// A pure ack repeating `ack`. On the third, take packet `ack` as lost: retransmit it now
    /// instead of waiting for the retransmit timeout (at least a second), halve the window, and
    /// enter recovery until everything sent so far is acked (TCP's fast retransmit and
    /// recovery, RFC 5681 and NewReno, RFC 6582).
    fn on_duplicate_ack(&mut self, ack: u32) -> io::Result<()> {
        self.duplicate_acks += 1;
        if self.duplicate_acks != LATER_ARRIVALS_THAT_MEAN_LOSS
            || self.fast_recovery_until.is_some()
        {
            return Ok(());
        }
        self.enter_fast_recovery();
        self.retransmit_now(ack)
    }

    /// Halve the window for a loss, once until everything sent so far is acked.
    fn enter_fast_recovery(&mut self) {
        if self.fast_recovery_until.is_some() {
            return;
        }
        let old_cwnd = self.cwnd;
        // Not `inflight`, which leaves out what was selectively acked.
        let unacked = (self.seq - self.remote_acked) as usize * UDX_MTU;
        self.ssthresh = (unacked.min(self.cwnd) / 2).max(2 * UDX_MTU);
        self.cwnd = self.ssthresh;
        self.fast_recovery_until = Some(self.seq);
        debug!(
            lid = self.local_id,
            rid = self.remote_id,
            first_unacked = self.remote_acked,
            "packet loss, entering fast recovery; cwnd {} -> {}",
            old_cwnd,
            self.cwnd
        );
    }

    /// Find the packets lost according to the selective acks, for
    /// [`Self::flush_waiting_packets`] to send again as the window allows. Going by the order of
    /// transmission, not of sequence numbers, this also finds retransmissions that were lost.
    fn detect_lost_packets(&mut self) -> io::Result<()> {
        if self.outgoing.len() == (self.seq - self.remote_acked) as usize {
            // None selectively acked.
            return Ok(());
        }
        for seq in self.remote_acked..self.seq {
            let Some(packet) = self.outgoing.get(&seq).map(Arc::clone) else {
                continue;
            };
            let is_lost = packet.last_transmission.load(Ordering::SeqCst)
                + LATER_ARRIVALS_THAT_MEAN_LOSS
                <= self.latest_arrived_transmission;
            if is_lost && !packet.waiting.load(Ordering::SeqCst) {
                self.enter_fast_recovery();
                count_retransmit(&packet)?;
                packet.waiting.store(true, Ordering::SeqCst);
                self.inflight -= packet.len();
            }
        }
        Ok(())
    }

    /// Send packet `seq` again at once, outside the congestion window (it is already counted
    /// in `inflight`). Nothing to do if it was acked meanwhile, or if the retransmit timeout
    /// already queued it.
    fn retransmit_now(&mut self, seq: u32) -> io::Result<()> {
        self.send_again(seq)?;
        self.rto_timeout
            .as_mut()
            .reset(tokio::time::Instant::now().checked_add(self.rto).unwrap());
        Ok(())
    }

    /// Queue packet `seq` to be sent again, outside the congestion window. Leaves the
    /// retransmit timeout alone.
    fn send_again(&mut self, seq: u32) -> io::Result<()> {
        let Some(packet) = self.outgoing.get(&seq) else {
            return Ok(());
        };
        if packet.waiting.load(Ordering::SeqCst) {
            return Ok(());
        }
        count_retransmit(packet)?;
        let packet = Arc::clone(packet);
        self.queue_data_packet(packet);
        self.wake_driver();
        Ok(())
    }

    fn queue_data_packet(&mut self, packet: Arc<Packet>) {
        self.transmission_count += 1;
        packet
            .last_transmission
            .store(self.transmission_count, Ordering::SeqCst);
        self.send_queue.push_back(PacketRef::Shared(packet));
    }

    // fn send_acks(&mut self) {
    //     let prev = self.ack;
    //     // trace!(
    //     //     lid = self.local_id,
    //     //     rid = self.remote_id,
    //     //     "START QUEUE ACKS @ {}",
    //     //     self.ack
    //     // );

    //     while self.incoming.contains_key(&self.ack) {
    //         self.ack += 1;
    //         self.send_state_packet();
    //     }
    //     if prev < self.ack {
    //         trace!(
    //             lid = self.local_id,
    //             rid = self.remote_id,
    //             "send acks from {} to {}",
    //             prev,
    //             self.ack
    //         );
    //     }
    // }

    fn handle_incoming_max_remote_ack(&mut self, ack: u32) -> io::Result<()> {
        if ack <= self.remote_acked {
            return Ok(());
        }
        self.duplicate_acks = 0;
        self.loss_probes_without_progress = 0;

        while self.remote_acked < ack {
            // Already removed if it was selectively acked.
            if let Some(packet) = self.outgoing.remove(&self.remote_acked) {
                self.handle_remote_ack_for_packet(&packet);
            }
            self.remote_acked += 1;
        }

        self.wake_writer_if_there_is_room();

        // reset rto, since things are moving forward.
        self.rto_timeout
            .as_mut()
            .reset(tokio::time::Instant::now().checked_add(self.rto).unwrap());
        self.arm_loss_probe();

        if let Some(recovery_point) = self.fast_recovery_until {
            if self.remote_acked >= recovery_point {
                self.fast_recovery_until = None;
            } else if self
                .outgoing
                .get(&self.remote_acked)
                .is_some_and(|packet| packet.transmits.load(Ordering::SeqCst) == 0)
            {
                // A partial ack: the remote got the retransmission but is still missing the
                // packet after it, lost in the same burst. Send that one too, now, unless
                // selective acks already showed that it was lost.
                self.retransmit_now(self.remote_acked)?;
            }
        }
        Ok(())
    }

    fn handle_remote_ack_for_packet(&mut self, packet: &Packet) {
        if !packet.waiting.load(Ordering::SeqCst) {
            self.inflight -= packet.buf.len();
        }
        self.stats.inflight_bytes -= packet.data_len();
        self.stats.inflight_packets -= 1;

        // Of a packet sent more than once, we cannot tell which transmission arrived.
        if packet.transmits.load(Ordering::SeqCst) == 0 {
            self.latest_arrived_transmission = self
                .latest_arrived_transmission
                .max(packet.last_transmission.load(Ordering::SeqCst));
        }

        // recalculate timings
        // Karn's rule: only a packet sent once gives an unambiguous round trip time.
        if !packet.time_sent.is_empty() && packet.transmits.load(Ordering::SeqCst) == 0 {
            let rtt = packet.time_sent.elapsed();
            // First round trip time sample
            if !self.has_rtt_sample {
                self.has_rtt_sample = true;
                self.srtt = rtt;
                self.rttvar = rtt / 2;
                self.rto = self.srtt + UDX_CLOCK_GRANULARITY_MS.max(4 * self.rttvar);
            } else {
                let delta = self.srtt.abs_diff(rtt);
                // RTTVAR <- (1 - beta) * RTTVAR + beta * |SRTT - R'| where beta is 1/4
                self.rttvar = (3 * self.rttvar + delta) / 4;
                // SRTT <- (1 - alpha) * SRTT + alpha * R' where alpha is 1/8
                self.srtt = (7 * self.srtt + rtt) / 8;
            }
            // RTO <- SRTT + max (G, K*RTTVAR) where K is 4 maxed with 1s
            self.rto = Duration::from_millis(1000)
                .max(self.srtt + UDX_CLOCK_GRANULARITY_MS.max(4 * self.rttvar));
        }

        // If this packet was queued for sending we need to remove it from the queue.
        packet.skip.store(true, Ordering::SeqCst);
    }

    fn wake_writer_if_there_is_room(&mut self) {
        if (self.inflight + UDX_MTU) <= self.cwnd
            && let Some(waker) = self.write_waker.take()
        {
            waker.wake();
        }
    }

    /// Packets the remote has although it is missing earlier ones. Each selective ack is the first
    /// sequence number of a range, and the one after its last.
    fn handle_incoming_sacks(&mut self, buf: &[u8]) {
        for range in buf.as_chunks::<SELECTIVE_ACK_SIZE>().0 {
            let (start, end) = range.split_at(4);
            // The remote can claim anything, so only look at what it may not have acked yet.
            let start = read_u32_le(start).max(self.remote_acked);
            let end = read_u32_le(end).min(self.seq);
            for seq in start..end {
                if let Some(packet) = self.outgoing.remove(&seq) {
                    self.handle_remote_ack_for_packet(&packet);
                }
            }
        }
        self.wake_writer_if_there_is_room();
    }

    /// The ranges of packets we have after the first missing one, encoded as
    /// [`Self::handle_incoming_sacks`] reads them.
    fn encode_selective_acks(&self) -> Vec<u8> {
        let mut ranges: Vec<Range<u32>> = Vec::new();
        for (&seq, _) in self.incoming.range(self.ack..) {
            if let Some(range) = ranges.last_mut()
                && range.end == seq
            {
                range.end += 1;
            } else if ranges.len() < UDX_MAX_SACKS {
                ranges.push(seq..seq + 1);
            } else {
                break;
            }
        }
        ranges
            .iter()
            .flat_map(|range| [range.start, range.end])
            .flat_map(u32::to_le_bytes)
            .collect()
    }

    // fn process_packet
    fn handle_incoming(&mut self, mut packet: IncomingPacket) {
        trace!(
            lid = self.local_id,
            rid = self.remote_id,
            seq = self.seq,
            ack = self.ack,
            rack = self.remote_acked,
            "handle incoming typ {} seq {} ack {}",
            packet.header.typ,
            packet.header.seq,
            packet.header.ack
        );

        // check firewall.
        let pass = self
            .on_firewall
            .as_ref()
            .map(|on_firewall| on_firewall(packet.from))
            .unwrap_or(true);
        if !pass {
            return;
        }

        self.stats.rx_packets += 1;

        let path = packet.path();
        if (path.from, path.arrived_on) == (self.remote_addr, self.socket_id) {
            self.first_packet_on_this_path.arrived(());
        } else if let FirstArrival::Awaited(_) = self.first_packet_on_another_path {
            debug!(lid = self.local_id, from = %path.from, "a packet on another path");
            self.first_packet_on_another_path.arrived(path);
        }

        // TODO: Support relay
        // if (stream->relay_to) return relay_packet(stream, buf, buf_len, type, seq, ack);

        // Between the header and the data are selective acks, or the padding libudx probes for a
        // larger packet size with. A packet with only selective acks may not say how long they are.
        let data_offset = packet.header.data_offset;
        if data_offset > packet.buf.len() {
            return;
        }
        let before_data = packet.buf.split_to(data_offset);
        if packet.has_type(UDX_HEADER_SACK) {
            let sacks = if data_offset > 0 {
                before_data
            } else {
                packet.buf.clone()
            };
            self.handle_incoming_sacks(&sacks);
        }

        // done with header processing.

        let header = packet.header.clone();

        if packet.has_type(UDX_HEADER_DESTROY) && packet.seq() >= self.ack {
            self.abort(UdxError::destroyed_by_remote());
            return;
        }

        // process incoming data, and the END, which is numbered as data is
        if packet.has_type(UDX_HEADER_DATA_OR_END) {
            self.stats.rx_bytes += packet.data_len();
            let seq = packet.seq();
            // ignore packets older than what we acked already
            if seq >= self.ack {
                if packet.has_type(UDX_HEADER_END) {
                    self.remote_end = Some(seq);
                }
                if self.error().is_some() {
                    // We closed, so it is acked and not kept.
                    packet.buf.clear();
                }
                self.incoming.insert(seq, packet);
            }

            // self.out_of_order += 1;

            // increase ack for in-order packets
            while self.incoming.contains_key(&self.ack) {
                self.ack += 1;
                // self.out_of_order -= 1;
            }

            // packet is next in line, wake the read waker.
            if seq <= self.ack
                && let Some(waker) = self.read_waker.take()
            {
                waker.wake();
            }
            self.send_state_packet();
            if self.remote_ended() {
                self.terminate(UdxError::closed_by_remote());
            }
        }

        // TODO: message packets
        // if packet.has_type(UDX_HEADER_MESSAGE) {
        //     self.handle_recv_message(packet)
        // }

        // let is_limited = self.inflight + 2 * UDX_MSS < self.cwnd * UDX_MSS;

        // congestion control..
        if header.ack > self.remote_acked {
            if self.cwnd < self.ssthresh {
                self.cwnd += UDX_MTU;
            } else {
                self.cwnd += ((UDX_MTU * UDX_MTU) / self.cwnd).max(1);
            }
        }
    }

    // fn ack_update(&mut self, acked: usize, is_limited: bool) {}

    fn read_next(&mut self, buf: &mut tokio::io::ReadBuf<'_>) -> io::Result<bool> {
        let mut did_read = false;
        while let Some(mut packet) = self.incoming.remove(&self.read_cursor) {
            let start = packet.read_offset;
            let len = packet.buf.len() - start;
            if len > buf.remaining() {
                let end = start + buf.remaining();
                buf.put_slice(&packet.buf[start..end]);
                packet.read_offset = end;
                self.incoming.insert(packet.header.seq, packet);
                did_read = true;
                break;
            }

            buf.put_slice(&packet.buf[start..]);
            // An END carries no data, and reading nothing would mean the end.
            did_read |= len > 0;
            self.read_cursor += 1;
        }
        Ok(did_read)
    }

    fn stats(&self) -> &StreamStats {
        &self.stats
    }

    fn send_state_packet(&mut self) {
        let selective_acks = self.encode_selective_acks();
        let typ = if selective_acks.is_empty() {
            0
        } else {
            UDX_HEADER_SACK
        };
        let packet = self.create_packet(typ, &selective_acks);
        self.send_queue.push_back(PacketRef::Owned(packet));
        self.wake_driver();
        self.stats.tx_packets += 1;
    }

    fn send_data_packet(&mut self, buf: &[u8]) -> usize {
        let len = buf.len().min(UDX_MAX_DATA_SIZE);
        if self.inflight + len > self.cwnd {
            return 0;
        }
        self.send_sequenced_packet(UDX_HEADER_DATA, &buf[..len]);
        len
    }

    /// Send a packet that the remote acks, and that is sent again until it does.
    fn send_sequenced_packet(&mut self, typ: u32, buf: &[u8]) {
        let packet = self.create_packet(typ, buf);
        // The socket driver stamps the real send time once the datagram is out, but on a fast
        // link the ack can be handled before that, and a packet without a send time gives no
        // round-trip sample. Stamp it now so it always does, at worst a little long.
        packet.time_sent.set_now();
        let packet = Arc::new(packet);

        if self.remote_acked == self.seq {
            // First packet outstanding: start waiting for its ack.
            self.arm_loss_probe();
        }
        self.seq += 1;

        self.stats.inflight_bytes += packet.data_len();
        self.stats.tx_bytes += packet.data_len();
        self.stats.tx_packets += 1;
        self.stats.inflight_packets += 1;

        self.outgoing.insert(packet.seq(), Arc::clone(&packet));
        // if self.send_queue.is_empty() {
        self.inflight += packet.buf.len();
        self.queue_data_packet(packet);
        // } else {
        //     packet.waiting.store(true, Ordering::SeqCst);
        // }
        self.wake_driver();
    }
}

impl AsyncWrite for UdxStreamInner {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if let Some(error) = self.error() {
            return Poll::Ready(Err(error.clone().into()));
        }
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let mut written = 0;
        loop {
            if written >= buf.len() {
                return Poll::Ready(Ok(written));
            }
            let n = self.send_data_packet(&buf[written..]);
            if n == 0 {
                return if written == 0 {
                    self.write_waker = Some(cx.waker().clone());
                    Poll::Pending
                } else {
                    Poll::Ready(Ok(written))
                };
            }
            written += n;
        }
    }
    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }
}

impl AsyncRead for UdxStreamInner {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        // trace!(
        //     "poll read @ {} incoming len {}",
        //     self.ack,
        //     self.incoming.len()
        // );
        let did_read = self.read_next(buf)?;
        if !did_read {
            if let Some(error) = self.error() {
                return Poll::Ready(Err(error.clone().into()));
            }
            self.read_waker = Some(cx.waker().clone());
            Poll::Pending
        } else {
            Poll::Ready(Ok(()))
        }
    }
}

impl Debug for UdxStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = self.0.lock("UdxStream::debug");
        write!(f, "{:#?}", *inner)
    }
}

/// Count one more transmission of `packet`, failing once it has been sent
/// [`UDX_MAX_TRANSMITS`] times without being acked.
fn count_retransmit(packet: &Packet) -> io::Result<()> {
    packet
        .transmits
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |transmits| {
            (transmits <= UDX_MAX_TRANSMITS as usize).then_some(transmits + 1)
        })
        .map(|_| ())
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "Max retransmits reached without ack",
            )
        })
}
