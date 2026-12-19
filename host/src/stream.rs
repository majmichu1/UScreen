use crate::capture::VideoPacket;
use anyhow::Result;
use bytes::Bytes;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, Notify};
use tracing::{error, info, warn};

const PACKET_TYPE_CONFIG: u8 = 0;
const PACKET_TYPE_FRAME: u8 = 1;

/// If more than this many frames are queued for a client, skip ahead to the
/// most recent IDR instead of letting latency accumulate.
const MAX_BACKLOG: usize = 2;

/// Keep the encoded queue short. When FFmpeg stalls on its output pipe,
/// the helper can replace unsent raw frames without breaking the GOP.
#[derive(Clone)]
pub struct VideoSender {
    pub packets: broadcast::Sender<VideoPacket>,
    #[cfg(not(feature = "inproc-encoder"))]
    drained: Arc<Notify>,
}

#[derive(Clone)]
pub struct VideoSubscriptions {
    tx: broadcast::WeakSender<VideoPacket>,
    drained: Arc<Notify>,
}

pub fn video_channel() -> (VideoSender, VideoSubscriptions) {
    let (tx, _) = broadcast::channel(8);
    let subscriptions = VideoSubscriptions {
        tx: tx.downgrade(),
        drained: Arc::new(Notify::new()),
    };
    let sender = VideoSender {
        packets: tx,
        #[cfg(not(feature = "inproc-encoder"))]
        drained: subscriptions.drained.clone(),
    };
    (sender, subscriptions)
}

impl VideoSender {
    #[cfg(not(feature = "inproc-encoder"))]
    pub async fn wait_for_room(&self) {
        // A slow client must not pace another client. A disconnected or
        // blocked reader must not stop the encoder indefinitely either.
        let full = || self.packets.receiver_count() == 1 && self.packets.len() >= MAX_BACKLOG;
        if full() {
            let _ = tokio::time::timeout(std::time::Duration::from_millis(50), async {
                while full() {
                    self.drained.notified().await;
                }
            })
            .await;
        }
    }
}

/// Kernel send-buffer cap, in bytes. Roughly a couple of frames' worth at the
/// rates this streams at — enough to absorb scheduling jitter, too small to
/// hide a genuinely slow link.
const SEND_BUFFER_BYTES: libc::c_int = 128 * 1024;

pub struct StreamConfig {
    pub video_port: u16,
    /// This run's session token; `None` disables the check.
    pub token: Option<String>,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self { video_port: 8890, token: None }
    }
}

/// How long a client gets to present the token before the socket is closed.
const AUTH_TIMEOUT: tokio::time::Duration = tokio::time::Duration::from_secs(3);

pub struct StreamServer {
    config: StreamConfig,
    running: Arc<AtomicBool>,
    codec_config: Arc<Mutex<Option<Bytes>>>,
    /// Ask the in-process encoder for a keyframe on join or packet loss.
    idr_wanted: Arc<AtomicBool>,
}

impl StreamServer {
    pub fn new(
        config: StreamConfig,
        codec_config: Arc<Mutex<Option<Bytes>>>,
        idr_wanted: Arc<AtomicBool>,
    ) -> Self {
        Self {
            config,
            running: Arc::new(AtomicBool::new(false)),
            codec_config,
            idr_wanted,
        }
    }

    pub async fn run(&self, video: VideoSubscriptions) -> Result<()> {
        self.running.store(true, Ordering::SeqCst);

        // Loopback only. The tablet reaches us through `adb reverse`, where the
        // adb server on this machine opens the connection locally — binding all
        // interfaces would put an unauthenticated live view of the screen on
        // the LAN for anyone who cares to connect.
        let addr = format!("127.0.0.1:{}", self.config.video_port);
        let listener = TcpListener::bind(&addr).await?;

        info!("Stream server on tcp://{}", addr);

        let running = self.running.clone();

        loop {
            let accept = tokio::select! {
                res = listener.accept() => res,
                _ = async {
                    while running.load(Ordering::SeqCst) {
                        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
                    }
                } => break,
            };

            let (socket, peer) = match accept {
                Ok(s) => s,
                Err(e) => {
                    error!("Accept failed: {}", e);
                    continue;
                }
            };

            info!("Client connected: {}", peer);
            let video = video.clone();
            let cc = self.codec_config.clone();
            let token = self.config.token.clone();
            let idr_wanted = self.idr_wanted.clone();
            tokio::spawn(async move {
                if let Err(e) = Self::handle_client(socket, video, cc, token, idr_wanted).await {
                    warn!("Client {} disconnected: {}", peer, e);
                }
                info!("Client {} session ended", peer);
            });
        }

        Ok(())
    }

    async fn handle_client(
        mut socket: TcpStream,
        video: VideoSubscriptions,
        codec_config: Arc<Mutex<Option<Bytes>>>,
        token: Option<String>,
        idr_wanted: Arc<AtomicBool>,
    ) -> Result<()> {
        // Disable Nagle's algorithm for lower latency
        socket.set_nodelay(true)?;

        // Nothing leaves this socket until the client has proved it is the
        // tablet we launched. The first 64 bytes are the session token in
        // hex; anything else, or silence, and the connection is dropped.
        if let Some(expected) = token.as_deref() {
            use tokio::io::AsyncReadExt;
            let mut buf = [0u8; 64];
            let read = tokio::time::timeout(AUTH_TIMEOUT, socket.read_exact(&mut buf)).await;
            let ok = matches!(read, Ok(Ok(_)))
                && std::str::from_utf8(&buf)
                    .map(|t| crate::runtime::token_matches(expected, t))
                    .unwrap_or(false);
            if !ok {
                warn!("Video client did not present a valid session token — dropped. \
                       An app older than 1.1.0 cannot authenticate: update it.");
                return Ok(());
            }
        }

        // Only authenticated readers count towards encoder backpressure.
        let Some(mut rx) = video.tx.upgrade().map(|tx| tx.subscribe()) else {
            return Ok(());
        };

        // Ask for a keyframe now rather than letting this client stare at
        // nothing until the next scheduled one. Only after it has
        // authenticated: any local process can open this port, and before the
        // check it could force a keyframe, which costs the real tablet a burst
        // of bitrate, as often as it liked.
        idr_wanted.store(true, Ordering::SeqCst);

        // Cap the kernel send buffer. Linux auto-tunes this into the megabytes,
        // which on a link slower than the encoder means frames sit invisibly in
        // the socket instead of surfacing as backpressure — the skip-ahead
        // logic below never sees them, and the delay lands on screen instead.
        // A small buffer makes a slow link show up immediately as a blocked
        // write, which is exactly what the backlog handling needs to react to.
        Self::set_send_buffer(&socket, SEND_BUFFER_BYTES);

        let mut last_sent_config: Option<Bytes> = None;

        // Send cached codec config (SPS/PPS) so MediaCodec can configure.
        // If not yet available, wait briefly for it.
        let mut retries = 0;
        loop {
            let codec_data: Option<Bytes> = codec_config.lock().ok().and_then(|g| g.clone());
            if let Some(config) = codec_data {
                info!("Sending codec config to client ({} bytes)", config.len());
                Self::write_packet(&mut socket, PACKET_TYPE_CONFIG, &config).await?;
                socket.flush().await?;
                last_sent_config = Some(config);
                break;
            }
            retries += 1;
            if retries > 50 {
                // 5 seconds
                warn!("Codec config not available after 5s, starting stream without it");
                break;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        }

        // New clients can only start decoding at an IDR
        let mut wait_for_idr = true;
        let mut dropped: u64 = 0;
        let mut lagged = 0;

        loop {
            let first = match rx.recv().await {
                Ok(d) => d,
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    lagged += n;
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            };

            // Drain whatever else is already queued so we can see how far
            // behind this client is.
            let mut batch = vec![first];
            loop {
                match rx.try_recv() {
                    Ok(p) => batch.push(p),
                    Err(broadcast::error::TryRecvError::Lagged(n)) => {
                        lagged += n;
                        batch.clear();
                    }
                    Err(_) => break,
                }
            }

            video.drained.notify_one();
            if lagged > 0 {
                warn!("Client lagged {} frames, resuming at next IDR", lagged);
                lagged = 0;
                wait_for_idr = true;
                if !batch.iter().any(|p| p.is_idr) {
                    idr_wanted.store(true, Ordering::Relaxed);
                }
            }

            // Too far behind: jump to the freshest IDR if one is queued.
            // Frames before an IDR are never needed to decode what follows it.
            if batch.len() > MAX_BACKLOG {
                if let Some(pos) = batch.iter().rposition(|p| p.is_idr) {
                    dropped += pos as u64;
                    batch.drain(..pos);
                }
            }

            let current_config = codec_config.lock().ok().and_then(|g| g.clone());
            if let Some(config) = current_config {
                if last_sent_config.as_ref() != Some(&config) {
                    info!(
                        "Sending refreshed codec config to client ({} bytes)",
                        config.len()
                    );
                    Self::write_packet(&mut socket, PACKET_TYPE_CONFIG, &config).await?;
                    last_sent_config = Some(config);
                    wait_for_idr = true;
                }
            }

            for packet in batch {
                if wait_for_idr {
                    if !packet.is_idr {
                        dropped += 1;
                        continue;
                    }
                    if dropped > 0 {
                        info!("Resumed at IDR after dropping {} frames", dropped);
                        dropped = 0;
                    }
                    wait_for_idr = false;
                }
                Self::write_frame(&mut socket, packet.seq, &packet.data).await?;
            }

            // Flush once per batch for lowest latency without extra syscalls
            socket.flush().await?;
        }

        Ok(())
    }

    /// Best-effort: a kernel that refuses the hint is not a reason to fail the
    /// connection, it just means latency behaves as it did before.
    fn set_send_buffer(socket: &TcpStream, bytes: libc::c_int) {
        use std::os::fd::AsRawFd;
        let fd = socket.as_raw_fd();
        let rc = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                &bytes as *const libc::c_int as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            warn!(
                "Could not set SO_SNDBUF: {}",
                std::io::Error::last_os_error()
            );
        }
    }

    async fn write_packet(socket: &mut TcpStream, packet_type: u8, payload: &[u8]) -> Result<()> {
        let packet_len = payload.len() + 1;
        let len_buf = (packet_len as u32).to_be_bytes();
        socket.write_all(&len_buf).await?;
        socket.write_all(&[packet_type]).await?;
        socket.write_all(payload).await?;
        Ok(())
    }

    /// Frame packets carry a 4-byte big-endian sequence number after the type
    /// byte. The tablet hands it to the decoder as the presentation timestamp
    /// and echoes it back once the frame is on screen, which is what makes
    /// end-to-end latency measurable on a single clock.
    async fn write_frame(socket: &mut TcpStream, seq: u32, payload: &[u8]) -> Result<()> {
        let packet_len = payload.len() + 1 + 4;
        socket.write_all(&(packet_len as u32).to_be_bytes()).await?;
        socket.write_all(&[PACKET_TYPE_FRAME]).await?;
        socket.write_all(&seq.to_be_bytes()).await?;
        socket.write_all(payload).await?;
        Ok(())
    }

    /// Counterpart to `run`; shutdown currently goes through task
    /// cancellation instead, but leaving this makes the lifecycle explicit.
    #[allow(dead_code)]
    pub fn stop(&self) {
        self.running.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;
    use tokio::time::{timeout, Duration};

    fn send(sender: &VideoSender, seq: u32, is_idr: bool) {
        let packet = VideoPacket {
            seq,
            is_idr,
            data: Bytes::from_static(b"image"),
        };
        assert!(sender.packets.send(packet).is_ok());
    }

    async fn sockets() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server, _) = listener.accept().await.unwrap();
        (server, client)
    }

    #[cfg(not(feature = "inproc-encoder"))]
    #[tokio::test]
    async fn pace_only_one_reader_and_bound_the_wait() {
        let (sender, subscriptions) = video_channel();
        assert_eq!(sender.packets.receiver_count(), 0);
        let mut reader = sender.packets.subscribe();
        send(&sender, 0, true);
        assert!(futures_util::poll!(std::pin::pin!(sender.wait_for_room())).is_ready());
        send(&sender, 1, false);
        let wait = sender.wait_for_room();
        tokio::pin!(wait);
        assert!(futures_util::poll!(&mut wait).is_pending());
        assert_eq!(reader.recv().await.unwrap().seq, 0);
        subscriptions.drained.notify_one();
        assert!(futures_util::poll!(&mut wait).is_ready());

        let other = sender.packets.subscribe();
        send(&sender, 2, false);
        assert!(futures_util::poll!(std::pin::pin!(sender.wait_for_room())).is_ready());
        drop(other);
        timeout(Duration::from_secs(1), sender.wait_for_room())
            .await
            .unwrap();
        assert_eq!(reader.len(), 2);
    }

    #[tokio::test]
    async fn failed_auth_does_not_subscribe_or_request_a_keyframe() {
        let (sender, video) = video_channel();
        let (server, mut client) = sockets().await;
        let request = Arc::new(AtomicBool::new(false));
        let session = StreamServer::handle_client(
            server,
            video,
            Arc::new(Mutex::new(None)),
            Some("a".repeat(64)),
            request.clone(),
        );
        tokio::pin!(session);
        assert!(futures_util::poll!(&mut session).is_pending());
        assert_eq!(sender.packets.receiver_count(), 0);
        client.write_all(&[b'b'; 64]).await.unwrap();
        timeout(Duration::from_secs(1), session)
            .await
            .unwrap()
            .unwrap();
        assert!(!request.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn overflow_resumes_only_at_a_keyframe() {
        for queued_idr in [false, true] {
            let (sender, video) = video_channel();
            let (server, mut client) = sockets().await;
            let request = Arc::new(AtomicBool::new(false));
            let config = Arc::new(Mutex::new(Some(Bytes::from_static(b"cfg"))));
            let session = tokio::spawn(StreamServer::handle_client(
                server,
                video,
                config,
                None,
                request.clone(),
            ));
            timeout(Duration::from_secs(2), async {
                let mut header = [0; 8];
                client.read_exact(&mut header).await.unwrap();
                assert_eq!(&header, b"\0\0\0\x04\0cfg");
                assert!(request.swap(false, Ordering::SeqCst));
                send(&sender, 0, true);
                let mut frame = [0; 14];
                client.read_exact(&mut frame).await.unwrap();
                assert_eq!(&frame, b"\0\0\0\x0a\x01\0\0\0\0image");

                // Fill the ring without yielding to the client task.
                for seq in 1..=10 {
                    send(&sender, seq, queued_idr && seq == 10);
                }
                while !sender.packets.is_empty() {
                    tokio::task::yield_now().await;
                }
                assert_eq!(request.load(Ordering::SeqCst), !queued_idr);
                if !queued_idr {
                    send(&sender, 11, true);
                }
                drop(sender);
                client.read_exact(&mut frame).await.unwrap();
                assert_eq!(frame[8], if queued_idr { 10 } else { 11 });
                assert_eq!(&frame[9..], b"image");
                session.await.unwrap().unwrap();
            })
            .await
            .unwrap();
        }
    }
}
