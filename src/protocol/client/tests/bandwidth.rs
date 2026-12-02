//! Synthetic loopback peers exercise real negotiation, decoding and FIFO credits.
use super::*;
use flate2::{Compress, Compression, FlushCompress};
use std::future::Future;

struct Peer {
    stream: TcpStream,
    events: Receiver<VncEvent>,
    commands: Sender<VncCommand>,
    encodings: Vec<i32>,
    width: u16,
    height: u16,
}

struct DecodedUpdate {
    rects: Vec<FbRect>,
    stats: BandwidthStats,
}

fn expected_encodings(quality: Option<u8>) -> Vec<i32> {
    // Protocol values are explicit so an incorrect production constant fails.
    let mut values = vec![1, 7, 16, 5, 0, -223, 0xc0a1_e5ceu32 as i32, -254];
    if let Some(quality) = quality {
        values.push(-32 + i32::from(quality));
    }
    values
}

async fn encodings(stream: &mut TcpStream) -> Vec<i32> {
    assert_eq!(stream.read_u8().await.unwrap(), 2, "expected SetEncodings");
    encoding_list(stream).await
}

async fn encoding_list(stream: &mut TcpStream) -> Vec<i32> {
    assert_eq!(stream.read_u8().await.unwrap(), 0);
    let count = stream.read_u16().await.unwrap();
    assert!(count <= 16);
    let mut values = Vec::new();
    for _ in 0..count {
        values.push(stream.read_i32().await.unwrap());
    }
    values
}

impl Peer {
    async fn request(&mut self, incremental: bool) {
        assert_eq!(self.stream.read_u8().await.unwrap(), 3);
        self.request_tail(incremental).await;
    }

    async fn request_tail(&mut self, incremental: bool) {
        let mut bytes = [3; 10];
        self.stream.read_exact(&mut bytes[1..]).await.unwrap();
        assert_eq!(&bytes[..6], &[3, u8::from(incremental), 0, 0, 0, 0]);
        assert_eq!(&bytes[6..8], &self.width.to_be_bytes());
        assert_eq!(&bytes[8..], &self.height.to_be_bytes());
    }

    async fn quality(&mut self, quality: Option<u8>) {
        assert_eq!(
            encodings(&mut self.stream).await,
            expected_encodings(quality)
        );
    }

    async fn request_with_optional_settings(&mut self) -> Option<Vec<i32>> {
        match self.stream.read_u8().await.unwrap() {
            2 => {
                let settings = encoding_list(&mut self.stream).await;
                self.request(true).await;
                Some(settings)
            }
            3 => {
                self.request_tail(true).await;
                None
            }
            other => panic!("unexpected client message: {other}"),
        }
    }

    async fn quiet(&mut self) {
        assert!(
            tokio::time::timeout(Duration::from_millis(40), self.stream.read_u8())
                .await
                .is_err(),
            "unexpected settings, duplicate request, or disconnect"
        );
    }

    async fn update(&self) -> DecodedUpdate {
        let mut rects = Vec::new();
        let mut stats = None;
        loop {
            match self.events.try_recv() {
                Ok(VncEvent::FramebufferRects(pixels)) => {
                    assert!(stats.is_none(), "pixels must precede bandwidth metadata");
                    rects.extend(pixels);
                }
                Ok(VncEvent::Bandwidth(observation)) => {
                    assert!(stats.replace(observation).is_none());
                }
                Ok(VncEvent::UpdateComplete(permit)) => {
                    drop(permit);
                    return DecodedUpdate {
                        rects,
                        stats: stats.expect("metadata must precede the completion fence"),
                    };
                }
                Ok(
                    VncEvent::DesktopSize(_, _)
                    | VncEvent::DesktopName(_)
                    | VncEvent::ProfileUpdate(_),
                ) => {}
                Ok(VncEvent::Error(error)) => panic!("client failed: {error}"),
                Ok(_) => panic!("unexpected client event"),
                Err(crossbeam_channel::TryRecvError::Empty) => {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                Err(error) => panic!("client event channel closed: {error}"),
            }
        }
    }

    async fn send(&mut self, packet: &[u8]) -> DecodedUpdate {
        self.stream.write_all(packet).await.unwrap();
        let update = self.update().await;
        assert_eq!(update.stats.update_bytes, packet.len() as u64);
        update
    }
}

async fn fixture<F, Fut>(mode: QualityMode, width: u16, height: u16, scenario: F)
where
    F: FnOnce(Peer) -> Fut,
    Fut: Future<Output = Peer>,
{
    tokio::time::timeout(Duration::from_secs(8), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut connection = params(listener.local_addr().unwrap().port());
        connection.quality = mode;
        let (events_tx, events_rx) = crossbeam_channel::unbounded();
        let (commands_tx, commands_rx) = crossbeam_channel::unbounded();
        let server = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.set_nodelay(true).unwrap();
            handshake(&mut stream, b"RFB 003.008\n", 8).await;
            server_init(&mut stream, width, height, 7).await;
            let mut format = [0; 20];
            stream.read_exact(&mut format).await.unwrap();
            assert_eq!(
                format,
                [0, 0, 0, 0, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]
            );
            let encodings = encodings(&mut stream).await;
            let mut peer = Peer {
                stream,
                events: events_rx,
                commands: commands_tx,
                encodings,
                width,
                height,
            };
            peer.request(false).await;
            let mut peer = scenario(peer).await;
            peer.commands.send(VncCommand::Disconnect).unwrap();
            assert!(peer.stream.read_u8().await.is_err());
        };
        let (result, ()) = tokio::join!(
            VncClient::connect(&connection, events_tx, commands_rx),
            server
        );
        result.unwrap();
    })
    .await
    .expect("bandwidth loopback fixture timed out");
}

fn rect(encoding: i32, width: u16, height: u16, payload: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0; 4];
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&encoding.to_be_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

fn update(rectangles: &[Vec<u8>]) -> Vec<u8> {
    let mut bytes = vec![0, 0];
    bytes.extend_from_slice(&(rectangles.len() as u16).to_be_bytes());
    for rectangle in rectangles {
        bytes.extend_from_slice(rectangle);
    }
    bytes
}

fn compact_length(length: usize) -> Vec<u8> {
    assert!(length < 1 << 22);
    if length < 128 {
        vec![length as u8]
    } else if length < 16384 {
        vec![(length as u8 & 0x7f) | 0x80, (length >> 7) as u8]
    } else {
        vec![
            (length as u8 & 0x7f) | 0x80,
            ((length >> 7) as u8 & 0x7f) | 0x80,
            (length >> 14) as u8,
        ]
    }
}

fn compressed(compressor: &mut Compress, input: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(input.len() + 128);
    let before = compressor.total_in();
    compressor
        .compress_vec(input, &mut output, FlushCompress::Sync)
        .unwrap();
    assert_eq!(compressor.total_in() - before, input.len() as u64);
    output
}

fn tight(compressor: &mut Compress, width: u16, height: u16, rgb: &[u8], reset: bool) -> Vec<u8> {
    assert_eq!(rgb.len(), width as usize * height as usize * 3);
    assert!(rgb.len() >= 12);
    let data = compressed(compressor, rgb);
    let mut payload = vec![u8::from(reset)];
    payload.extend(compact_length(data.len()));
    payload.extend(data);
    rect(7, width, height, &payload)
}

fn assert_rgb(update: &DecodedUpdate, width: u32, height: u32, rgb: &[u8]) {
    assert_eq!(update.rects.len(), 1);
    let rectangle = &update.rects[0];
    assert_eq!(
        (rectangle.x, rectangle.y, rectangle.w, rectangle.h),
        (0, 0, width, height)
    );
    let expected: Vec<_> = rgb
        .as_chunks::<3>()
        .0
        .iter()
        .flat_map(|p| [p[0], p[1], p[2], 255])
        .collect();
    assert_eq!(rectangle.rgba, expected);
}

#[tokio::test]
async fn initial_profiles_keep_complete_capabilities_and_lossless_omits_jpeg() {
    for (mode, quality) in [
        (QualityMode::Auto, Some(6)),
        (QualityMode::High, Some(8)),
        (QualityMode::Balanced, Some(6)),
        (QualityMode::Low, Some(2)),
        (QualityMode::Lossless, None),
    ] {
        fixture(mode, 2, 1, |mut peer| async move {
            assert_eq!(peer.encodings, expected_encodings(quality));
            let result = peer.send(&update(&[])).await;
            assert!(result.rects.is_empty());
            assert_eq!(result.stats.encoding, "No pixels");
            assert_eq!(result.stats.requested.jpeg_quality, quality);
            assert_eq!(result.stats.requested.compression, 2);
            peer.request(true).await;
            peer
        })
        .await;
    }
}

#[tokio::test]
async fn fragmented_payload_defers_quality_changes_and_coalesces_duplicate_modes() {
    fixture(QualityMode::Auto, 2, 1, |mut peer| async move {
        let packet = update(&[rect(0, 2, 1, &[0, 0, 255, 0, 255, 0, 0, 0])]);
        let split = packet.len() - 1;
        peer.stream.write_all(&packet[..split]).await.unwrap();
        peer.quiet().await;
        for mode in [QualityMode::Low, QualityMode::High, QualityMode::High] {
            peer.commands.send(VncCommand::SetQuality(mode)).unwrap();
        }
        peer.quiet().await;
        peer.stream.write_all(&packet[split..]).await.unwrap();
        let result = peer.update().await;
        assert_eq!(result.stats.requested.jpeg_quality, Some(6));
        assert_eq!(result.stats.encoding, "Raw");
        assert_eq!(result.stats.update_bytes, packet.len() as u64);
        assert_rgb(&result, 2, 1, &[255, 0, 0, 0, 0, 255]);
        peer.quality(Some(8)).await;
        peer.request(true).await;
        peer.commands
            .send(VncCommand::SetQuality(QualityMode::High))
            .unwrap();
        peer.quiet().await;
        peer
    })
    .await;
}

#[tokio::test]
async fn idle_lossless_selection_refreshes_once_and_keeps_input_responsive() {
    fixture(QualityMode::Auto, 2, 1, |mut peer| async move {
        peer.send(&update(&[rect(7, 2, 1, &[0x80, 128, 32, 64])]))
            .await;
        peer.request(true).await;
        peer.commands
            .send(VncCommand::SetQuality(QualityMode::Lossless))
            .unwrap();
        peer.quality(None).await;
        peer.request(false).await;
        peer.commands
            .send(VncCommand::KeyEvent {
                down: true,
                keysym: 65,
            })
            .unwrap();
        let mut key = [0; 8];
        peer.stream.read_exact(&mut key).await.unwrap();
        assert_eq!(key, [4, 1, 0, 0, 0, 0, 0, 65]);
        peer.quiet().await;

        let result = peer
            .send(&update(&[rect(0, 2, 1, &[10, 20, 30, 0, 40, 50, 60, 0])]))
            .await;
        assert_eq!(result.stats.requested.jpeg_quality, None);
        assert_rgb(&result, 2, 1, &[30, 20, 10, 60, 50, 40]);
        peer.request(true).await;
        peer.commands
            .send(VncCommand::SetQuality(QualityMode::Lossless))
            .unwrap();
        peer.quiet().await;
        peer.commands
            .send(VncCommand::SetQuality(QualityMode::Balanced))
            .unwrap();
        peer.quality(Some(6)).await;
        peer.quiet().await;
        peer
    })
    .await;
}

#[tokio::test]
async fn advertised_tight_jpeg_decodes_real_image_with_bounded_error() {
    let (width, height) = (64u16, 48u16);
    let mut rgb = Vec::new();
    for y in 0..height {
        for x in 0..width {
            rgb.extend([x as u8 * 3, y as u8 * 4, (x + y) as u8 * 2]);
        }
    }
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90)
        .encode(
            &rgb,
            u32::from(width),
            u32::from(height),
            image::ExtendedColorType::Rgb8,
        )
        .unwrap();
    let mut payload = vec![0x90];
    payload.extend(compact_length(jpeg.len()));
    payload.extend(jpeg);
    let packet = update(&[rect(7, width, height, &payload)]);
    fixture(QualityMode::Auto, width, height, |mut peer| async move {
        assert_eq!(peer.encodings, expected_encodings(Some(6)));
        let result = peer.send(&packet).await;
        assert_eq!(result.stats.encoding, "Tight");
        assert_eq!(result.stats.requested.jpeg_quality, Some(6));
        assert_eq!(result.rects.len(), 1);
        let rectangle = &result.rects[0];
        assert_eq!(
            (rectangle.x, rectangle.y, rectangle.w, rectangle.h),
            (0, 0, 64, 48)
        );
        assert_eq!(rectangle.rgba.len(), rgb.len() / 3 * 4);
        let pixels = rectangle.rgba.as_chunks::<4>().0;
        assert!(pixels.iter().all(|pixel| pixel[3] == 255));
        let squared_error: f64 = pixels
            .iter()
            .flat_map(|pixel| pixel[..3].iter().copied())
            .zip(rgb)
            .map(|(actual, expected)| (f64::from(actual) - f64::from(expected)).powi(2))
            .sum();
        let rmse = (squared_error / (64.0 * 48.0 * 3.0)).sqrt();
        assert!(rmse < 4.0, "JPEG pixels were corrupted: RMSE={rmse}");
        peer.request(true).await;
        peer
    })
    .await;
}

#[tokio::test]
async fn renegotiation_preserves_persistent_tight_and_zrle_streams() {
    fixture(QualityMode::Auto, 4, 1, |mut peer| async move {
        let mut tight_stream = Compress::new(Compression::fast(), true);
        let mut zrle_stream = Compress::new(Compression::fast(), true);
        for (index, mode, quality, colour) in [
            (0, QualityMode::Auto, 6, [20, 30, 40]),
            (1, QualityMode::High, 8, [80, 90, 100]),
            (2, QualityMode::Low, 2, [140, 150, 160]),
            (3, QualityMode::Balanced, 6, [200, 210, 220]),
        ] {
            if index != 0 {
                peer.commands.send(VncCommand::SetQuality(mode)).unwrap();
                peer.quality(Some(quality)).await;
            }
            let rgb = colour.repeat(4);
            let rectangle = if index % 2 == 0 {
                tight(&mut tight_stream, 4, 1, &rgb, false)
            } else {
                let data = compressed(&mut zrle_stream, &[1, colour[2], colour[1], colour[0]]);
                let mut payload = (data.len() as u32).to_be_bytes().to_vec();
                payload.extend(data);
                rect(16, 4, 1, &payload)
            };
            let result = peer.send(&update(&[rectangle])).await;
            assert_rgb(&result, 4, 1, &rgb);
            assert_eq!(result.stats.requested.jpeg_quality, Some(quality));
            assert_eq!(
                result.stats.encoding,
                if index % 2 == 0 { "Tight" } else { "ZRLE" }
            );
            peer.request(true).await;
        }
        peer
    })
    .await;
}

fn large_tight() -> Vec<u8> {
    let rgb: Vec<_> = (0..96 * 96 * 3).map(|index| (index * 17) as u8).collect();
    // Stored zlib blocks keep this deterministic fixture above the sampling
    // floor without relying on a particular compressor's ratio or random seed.
    tight(
        &mut Compress::new(Compression::none(), true),
        96,
        96,
        &rgb,
        true,
    )
}

async fn slow_update(peer: &mut Peer, packet: &[u8]) -> DecodedUpdate {
    peer.stream.write_all(&packet[..16]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(550)).await;
    peer.stream.write_all(&packet[16..]).await.unwrap();
    let result = peer.update().await;
    assert_eq!(result.stats.update_bytes, packet.len() as u64);
    result
}

async fn lower_automatic_quality(peer: &mut Peer) {
    let packet = update(&[large_tight()]);
    let mut current_quality = 6;
    let mut changed = false;
    for index in 0..3 {
        let result = slow_update(peer, &packet).await;
        assert_eq!(result.stats.requested.jpeg_quality, Some(current_quality));
        assert_eq!(result.stats.encoding, "Tight");
        if let Some(settings) = peer.request_with_optional_settings().await {
            assert!(index >= 1, "one slow sample cannot lower quality");
            assert!(!changed, "quality must not oscillate during sustained load");
            assert_eq!(settings, expected_encodings(Some(2)));
            changed = true;
            current_quality = 2;
        }
    }
    assert!(
        changed,
        "sustained slow Tight payloads did not lower quality"
    );
}

#[tokio::test]
async fn raw_and_mixed_fallbacks_do_not_trigger_ineffective_quality_changes() {
    for mixed in [false, true] {
        fixture(QualityMode::Auto, 96, 96, |mut peer| async move {
            let packet = if mixed {
                update(&[large_tight(), rect(0, 1, 1, &[1, 2, 3, 0])])
            } else {
                update(&[rect(0, 96, 96, &vec![0; 96 * 96 * 4])])
            };
            for _ in 0..3 {
                let result = slow_update(&mut peer, &packet).await;
                assert_eq!(result.stats.requested.jpeg_quality, Some(6));
                assert_eq!(result.stats.encoding, if mixed { "Mixed" } else { "Raw" });
                // A SetEncodings here would fail the expected request framing.
                peer.request(true).await;
            }
            peer.quiet().await;
            peer
        })
        .await;
    }
}

#[tokio::test]
async fn sustained_slow_tight_updates_lower_quality_and_keep_it_afterward() {
    fixture(QualityMode::Auto, 96, 96, |mut peer| async move {
        lower_automatic_quality(&mut peer).await;
        // The idle loop and a tiny subsequent update must not reset Auto to its
        // initial profile or manufacture recovery evidence from a cheap fill.
        peer.quiet().await;
        let result = peer
            .send(&update(&[rect(7, 96, 96, &[0x80, 0, 255, 0])]))
            .await;
        assert_eq!(result.stats.requested.jpeg_quality, Some(2));
        peer.request(true).await;
        peer.quiet().await;
        peer
    })
    .await;
}

#[tokio::test]
async fn interleaved_tight_fills_do_not_interrupt_a_wire_downgrade() {
    fixture(QualityMode::Auto, 96, 96, |mut peer| async move {
        let large = update(&[large_tight()]);
        let small = update(&[rect(7, 1, 1, &[0x80, 0, 255, 0])]);
        let mut quality = 6;
        let mut changes = 0;
        for index in 0..3 {
            let result = slow_update(&mut peer, &large).await;
            assert_eq!(result.stats.requested.jpeg_quality, Some(quality));
            assert_eq!(result.stats.encoding, "Tight");
            if let Some(settings) = peer.request_with_optional_settings().await {
                assert!(index > 0, "one slow observation must not change quality");
                assert_eq!(settings, expected_encodings(Some(2)));
                changes += 1;
                quality = 2;
            }

            let result = peer.send(&small).await;
            assert_eq!(result.stats.requested.jpeg_quality, Some(quality));
            assert_eq!(result.stats.encoding, "Tight");
            // The small update itself must never renegotiate quality.
            peer.request(true).await;
        }
        assert_eq!(changes, 1, "interleaved Tight fills hid sustained pressure");
        peer.quiet().await;
        peer
    })
    .await;
}

#[tokio::test]
async fn compact_large_tight_updates_restore_quality_after_link_recovery() {
    let mut seed = 0x1234_5678u32;
    let motif: Vec<_> = (0..4096)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        })
        .collect();
    let rgb: Vec<_> = (0..256 * 256 * 3)
        .map(|index| motif[index % motif.len()])
        .collect();
    let packet = update(&[tight(
        &mut Compress::new(Compression::fast(), true),
        256,
        256,
        &rgb,
        true,
    )]);
    assert!(packet.len() > 1024 + 20 && packet.len() < 16 * 1024);
    fixture(QualityMode::Auto, 256, 256, |mut peer| async move {
        lower_automatic_quality(&mut peer).await;
        let mut current_quality = 2;
        let mut recovered = false;
        for _ in 0..10 {
            // Waiting before the message begins represents server idle time,
            // not network/decoder work, and must not make a fast payload slow.
            tokio::time::sleep(Duration::from_millis(400)).await;
            let result = peer.send(&packet).await;
            assert_eq!(result.stats.requested.jpeg_quality, Some(current_quality));
            assert_rgb(&result, 256, 256, &rgb);
            if let Some(settings) = peer.request_with_optional_settings().await {
                assert!(!recovered, "recovery must respect the next cooldown");
                assert_eq!(settings, expected_encodings(Some(6)));
                recovered = true;
                current_quality = 6;
            }
        }
        assert!(
            recovered,
            "compact full updates could not escape low quality"
        );
        peer
    })
    .await;
}
