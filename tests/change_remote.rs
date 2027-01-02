//! A connected stream moves to another path: another address and stream id, from another socket. This
//! is how a connection made through a relay goes on directly once the peers reach each other.

mod js_sender;

use std::{
    io::{self, IoSliceMut},
    net::{SocketAddr, UdpSocket as PlainSocket},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use js_sender::{JsSender, contents};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use udx::{
    Transport, UdxSocket, UdxStream,
    udp::{RecvMeta, Transmit, UdpState},
};

const LOOPBACK: &str = "127.0.0.1:0";
const TRANSFER_BYTES: usize = 2_000_000;

/// The ids of the two streams, and of the relay's stream to each, which the peer sends to.
const A: u32 = 1;
const B: u32 = 2;
const RELAY_FOR_A: u32 = 100;
const RELAY_FOR_B: u32 = 200;

/// Forwards between streams A and B, which only know the relay's address and its own stream ids,
/// until dropped. Whatever is on its way then is lost.
struct Relay {
    address: SocketAddr,
    stopped: Arc<AtomicBool>,
}

impl Relay {
    fn start(a: SocketAddr, b: SocketAddr) -> io::Result<Self> {
        let socket = PlainSocket::bind(LOOPBACK)?;
        socket.set_read_timeout(Some(Duration::from_millis(10)))?;
        let address = socket.local_addr()?;
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        std::thread::spawn(move || {
            let mut packet = [0; 2048];
            while !stop.load(Ordering::SeqCst) {
                let Ok((length, _)) = socket.recv_from(&mut packet) else {
                    continue;
                };
                let (stream_id, destination) =
                    match u32::from_le_bytes(packet[4..8].try_into().unwrap()) {
                        RELAY_FOR_A => (B, b),
                        RELAY_FOR_B => (A, a),
                        other => panic!("a packet for stream {other} went to the relay"),
                    };
                packet[4..8].copy_from_slice(&stream_id.to_le_bytes());
                socket.send_to(&packet[..length], destination).unwrap();
            }
        });
        Ok(Self { address, stopped })
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
    }
}

async fn read(stream: &mut UdxStream, length: usize) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; length];
    tokio::time::timeout(Duration::from_secs(10), stream.read_exact(&mut bytes))
        .await
        .expect("timed out reading")?;
    Ok(bytes)
}

/// Whether `address` can be bound again soon. A socket closes on a task of its own.
async fn port_freed(address: SocketAddr) -> bool {
    for _ in 0..50 {
        if PlainSocket::bind(address).is_ok() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

/// With packets on their way through the relay, which are lost.
#[tokio::test(flavor = "multi_thread")]
async fn a_relayed_transfer_goes_on_directly_after_the_relay_stops() -> io::Result<()> {
    transfer_both_ways_and_move(true).await
}

/// With packets arriving both ways for a while, so out of order.
#[tokio::test(flavor = "multi_thread")]
async fn a_relayed_transfer_goes_on_directly_while_the_relay_works() -> io::Result<()> {
    transfer_both_ways_and_move(false).await
}

/// Transfer both ways at once through a relay, and move both streams to a direct path halfway. The
/// relay stops just before that, or else once all has arrived.
async fn transfer_both_ways_and_move(relay_stops_before_the_move: bool) -> io::Result<()> {
    let (a_relayed, b_relayed) = (UdxSocket::bind(LOOPBACK)?, UdxSocket::bind(LOOPBACK)?);
    let (a_direct, b_direct) = (UdxSocket::bind(LOOPBACK)?, UdxSocket::bind(LOOPBACK)?);
    let relay = Relay::start(a_relayed.local_addr()?, b_relayed.local_addr()?)?;
    let a = a_relayed.connect(relay.address, A, RELAY_FOR_A)?;
    let b = b_relayed.connect(relay.address, B, RELAY_FOR_B)?;

    let transfers = [(a.clone(), b.clone()), (b.clone(), a.clone())].map(|(mut from, mut to)| {
        let (half_read, half_read_receiver) = tokio::sync::oneshot::channel();
        let write = tokio::spawn(async move { from.write_all(&contents(TRANSFER_BYTES)).await });
        let read = tokio::spawn(async move {
            let mut received = read(&mut to, TRANSFER_BYTES / 2).await?;
            // Nobody waits for the slower of the two.
            let _ = half_read.send(());
            received.extend(read(&mut to, TRANSFER_BYTES / 2).await?);
            Ok::<_, io::Error>(received)
        });
        (write, read, half_read_receiver)
    });
    let [(write_a, read_b, b_half), (write_b, read_a, a_half)] = transfers;
    tokio::select! {
        half = b_half => half.unwrap(),
        half = a_half => half.unwrap(),
    }
    let _relay = (!relay_stops_before_the_move).then_some(relay);
    a.change_remote(&a_direct, b_direct.local_addr()?, B)?;
    b.change_remote(&b_direct, a_direct.local_addr()?, A)?;

    for (write, read) in [(write_a, read_b), (write_b, read_a)] {
        write.await.unwrap()?;
        assert!(
            read.await.unwrap()? == contents(TRANSFER_BYTES),
            "the bytes arrived wrong"
        );
    }
    assert_eq!(a.remote_addr(), b_direct.local_addr()?);
    Ok(())
}

/// The peers do not move at the same moment: the one still on the old path is heard there.
#[tokio::test]
async fn a_remote_that_has_not_moved_yet_is_still_heard() -> io::Result<()> {
    let (a_old, a_new) = (UdxSocket::bind(LOOPBACK)?, UdxSocket::bind(LOOPBACK)?);
    let b_socket = UdxSocket::bind(LOOPBACK)?;
    let mut a = a_old.connect(b_socket.local_addr()?, A, B)?;
    let mut b = b_socket.connect(a_old.local_addr()?, B, A)?;

    a.change_remote(&a_new, b_socket.local_addr()?, B)?;
    // The stream keeps its old socket open by itself.
    drop(a_old);
    b.write_all(b"the old way").await?;
    assert_eq!(read(&mut a, 11).await?, b"the old way");
    a.write_all(b"the new way").await?;
    assert_eq!(read(&mut b, 11).await?, b"the new way");
    Ok(())
}

/// The remote reaches another socket of ours before we know about it. What it sends there arrives, and
/// says where to move to.
#[tokio::test]
async fn a_remote_that_moves_first_is_heard_and_can_be_followed() -> io::Result<()> {
    let (main, punched) = (UdxSocket::bind(LOOPBACK)?, UdxSocket::bind(LOOPBACK)?);
    punched.share_streams_with(&main);
    let (b_relayed, b_direct) = (UdxSocket::bind(LOOPBACK)?, UdxSocket::bind(LOOPBACK)?);
    let relay = Relay::start(main.local_addr()?, b_relayed.local_addr()?)?;
    let mut a = punched
        .create_stream(A)?
        .connect_on(&main, relay.address, RELAY_FOR_A)?;
    let mut b = b_relayed.connect(relay.address, B, RELAY_FOR_B)?;
    b.write_all(b"relayed").await?;
    assert_eq!(read(&mut a, 7).await?, b"relayed");
    let moved = |a: &UdxStream| {
        let a = a.clone();
        std::future::poll_fn(move |cx| a.poll_first_packet_on_another_path(cx))
    };
    let waiting = tokio::spawn(moved(&a));
    tokio::task::yield_now().await;

    b.change_remote(&b_direct, punched.local_addr()?, A)?;
    b.write_all(b"direct").await?;
    assert_eq!(read(&mut a, 6).await?, b"direct");
    let first = tokio::time::timeout(Duration::from_secs(1), waiting)
        .await
        .expect("nobody was told")
        .unwrap()?;
    assert_eq!(first.from, b_direct.local_addr()?);
    assert_eq!(first.arrived_on, punched.id());

    a.change_remote(&punched, first.from, B)?;
    drop(relay);
    a.write_all(b"followed").await?;
    assert_eq!(read(&mut b, 8).await?, b"followed");

    let waiting = tokio::spawn(moved(&a));
    tokio::task::yield_now().await;
    drop(a.close());
    let ended = tokio::time::timeout(Duration::from_secs(1), waiting).await;
    assert!(ended.expect("nobody was told").unwrap().is_err());
    Ok(())
}

#[tokio::test]
async fn a_stream_that_moved_back_and_ended_frees_its_sockets() -> io::Result<()> {
    let (first, second) = (UdxSocket::bind(LOOPBACK)?, UdxSocket::bind(LOOPBACK)?);
    let addresses = [first.local_addr()?, second.local_addr()?];
    let b_socket = UdxSocket::bind(LOOPBACK)?;
    let b_address = b_socket.local_addr()?;
    let mut a = first.connect(b_address, A, B)?;
    let mut b = b_socket.connect(addresses[0], B, A)?;
    a.change_remote(&second, b_address, B)?;
    a.change_remote(&first, b_address, B)?;
    a.write_all(b"back again").await?;
    assert_eq!(read(&mut b, 10).await?, b"back again");

    drop((first, second));
    a.close().await;
    for address in addresses {
        assert!(port_freed(address).await, "{address} is still bound");
    }
    Ok(())
}

#[tokio::test]
async fn moves_that_cannot_work_are_refused() -> io::Result<()> {
    let (socket, other) = (UdxSocket::bind(LOOPBACK)?, UdxSocket::bind(LOOPBACK)?);
    let b_address = UdxSocket::bind(LOOPBACK)?.local_addr()?;
    let stream = socket.connect(b_address, A, B)?;

    let connected = other.connect(b_address, A, B)?;
    let error = stream.change_remote(&other, b_address, B).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    drop(connected);

    let with_half_open = UdxSocket::bind(LOOPBACK)?;
    let _half_open = with_half_open.create_stream(A)?;
    let error = stream
        .change_remote(&with_half_open, b_address, B)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);

    drop(stream.close());
    assert!(stream.change_remote(&socket, b_address, B).is_err());
    Ok(())
}

/// Fails whenever something is sent, which ends its socket.
#[derive(Debug)]
struct FailingTransport;

impl Transport for FailingTransport {
    fn poll_send(
        &mut self,
        _: &UdpState,
        _: &mut Context<'_>,
        _: &[Transmit],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(Err(io::ErrorKind::NetworkDown.into()))
    }

    fn poll_recv(
        &self,
        _: &mut Context<'_>,
        _: &mut [IoSliceMut<'_>],
        _: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        Poll::Pending
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(([127, 0, 0, 1], 1).into())
    }

    fn udp_state(&self) -> UdpState {
        UdpState::with_max_gso_segments(1)
    }
}

/// Although the stream can still receive on the socket it used before.
#[tokio::test]
async fn a_stream_ends_when_the_socket_it_moved_to_fails() -> io::Result<()> {
    let (socket, b_socket) = (UdxSocket::bind(LOOPBACK)?, UdxSocket::bind(LOOPBACK)?);
    let b_address = b_socket.local_addr()?;
    let mut stream = socket.connect(b_address, A, B)?;
    let failing = UdxSocket::with_transport(FailingTransport);
    stream.change_remote(&failing, b_address, B)?;
    drop(failing);

    stream.write_all(b"ends the socket").await?;
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Packets of two sizes, so sent in two batches.
    stream.write_all(&[0; 2000]).await?;
    let error = read(&mut stream, 1).await.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    Ok(())
}

/// JS moves to another socket while it sends, and we follow it there.
#[tokio::test(flavor = "multi_thread")]
async fn js_moves_and_we_follow() -> io::Result<()> {
    const BYTE_COUNT: usize = 5_000_000;
    let (first, second) = (UdxSocket::bind(LOOPBACK)?, UdxSocket::bind(LOOPBACK)?);
    let mut js = JsSender::start_moving(
        first.local_addr()?.port(),
        BYTE_COUNT,
        second.local_addr()?.port(),
    );
    let mut stream = first.connect(([127, 0, 0, 1], js.port).into(), 1, 1)?;
    // What JS sends before it moves.
    let mut received = read(&mut stream, BYTE_COUNT / 2).await?;
    let moved_to = js.moved_to_port();
    stream.change_remote(&second, ([127, 0, 0, 1], moved_to).into(), 1)?;
    received.extend(read(&mut stream, BYTE_COUNT / 2).await?);

    assert!(received == contents(BYTE_COUNT), "the bytes arrived wrong");
    // All is acked, on the new path.
    js.stats_when_done();
    Ok(())
}

/// The remote hears of a move though there is nothing to send, and its following is noticed, again with
/// nothing sent. Until then its packets still come through the relay, which do not count.
#[tokio::test]
async fn idle_streams_move_and_know_when_both_have() -> io::Result<()> {
    let (a_relayed, a_direct) = (UdxSocket::bind(LOOPBACK)?, UdxSocket::bind(LOOPBACK)?);
    let (b_relayed, b_direct) = (UdxSocket::bind(LOOPBACK)?, UdxSocket::bind(LOOPBACK)?);
    b_direct.share_streams_with(&b_relayed);
    let relay = Relay::start(a_relayed.local_addr()?, b_relayed.local_addr()?)?;
    let mut a = a_relayed.connect(relay.address, A, RELAY_FOR_A)?;
    let mut b = b_direct
        .create_stream(B)?
        .connect_on(&b_relayed, relay.address, RELAY_FOR_B)?;
    b.write_all(b"relayed").await?;
    assert_eq!(read(&mut a, 7).await?, b"relayed");

    a.change_remote(&a_direct, b_direct.local_addr()?, B)?;
    let b_hears = std::future::poll_fn(|cx| b.poll_first_packet_on_another_path(cx));
    let first = tokio::time::timeout(Duration::from_secs(1), b_hears)
        .await
        .expect("the remote did not hear of the move")?;
    assert_eq!(first.from, a_direct.local_addr()?);

    b.write_all(b"relayed").await?;
    assert_eq!(read(&mut a, 7).await?, b"relayed");
    let b_followed = {
        let a = a.clone();
        tokio::spawn(std::future::poll_fn(move |cx| {
            a.poll_first_packet_on_this_path(cx)
        }))
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!b_followed.is_finished());

    b.change_remote(&b_direct, first.from, A)?;
    tokio::time::timeout(Duration::from_secs(1), b_followed)
        .await
        .expect("nobody was told")
        .unwrap()
}
