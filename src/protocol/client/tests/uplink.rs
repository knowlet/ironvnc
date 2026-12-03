use super::*;

fn update(encoding: i32, width: u16, height: u16, payload: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0; 4];
    bytes[3] = 1;
    bytes.extend_from_slice(&[0; 4]);
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&encoding.to_be_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

#[tokio::test]
async fn ordered_input_arrives_before_the_rest_of_a_valid_update() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let connection = params(listener.local_addr().unwrap().port());
        let (events_tx, events) = crossbeam_channel::unbounded();
        let (commands, cmd_rx) = crossbeam_channel::unbounded();
        let fixture = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            handshake(&mut stream, b"RFB 003.008\n", 8).await;
            server_init(&mut stream, 2, 1, 7).await;
            read_setup(&mut stream).await;

            let mut message = update(enc::DESKTOP_SIZE, 3, 1, &[]);
            message[3] = 2;
            message.extend_from_slice(&update(enc::RAW, 3, 1, &[0, 0, 255, 0].repeat(3))[4..]);
            // A valid resize and the beginning of an ordinary Raw rectangle.
            stream.write_all(&message[..30]).await.unwrap();
            loop {
                if matches!(next_event(&events).await, VncEvent::DesktopSize(3, 1)) {
                    break;
                }
            }
            for command in [
                VncCommand::KeyEvent {
                    down: true,
                    keysym: 0xffe3,
                },
                VncCommand::PointerEvent {
                    buttons: 1,
                    x: 0,
                    y: 0,
                },
                VncCommand::KeyEvent {
                    down: false,
                    keysym: 0xffe3,
                },
                VncCommand::PointerEvent {
                    buttons: 0,
                    x: 1,
                    y: 0,
                },
            ] {
                commands.send(command).unwrap();
            }
            let mut keys = [0; 28];
            tokio::time::timeout(Duration::from_millis(250), stream.read_exact(&mut keys))
                .await
                .expect("input must not wait for the rest of the frame")
                .unwrap();
            assert_eq!(
                keys,
                [
                    4, 1, 0, 0, 0, 0, 0xff, 0xe3, 5, 1, 0, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0xff, 0xe3,
                    5, 0, 0, 1, 0, 0,
                ]
            );

            stream.write_all(&message[30..]).await.unwrap();
            let VncEvent::FramebufferRects(rectangles) = next_event(&events).await else {
                panic!("expected decoded pixels");
            };
            assert_eq!(rectangles.len(), 1);
            assert_eq!(rectangles[0].rgba, [255, 0, 0, 255].repeat(3));
            // One refresh for the new size, not one per queued input event.
            let mut request = [0; 10];
            stream.read_exact(&mut request).await.unwrap();
            assert_eq!(request, [3, 0, 0, 0, 0, 0, 0, 3, 0, 1]);
            commands.send(VncCommand::Disconnect).unwrap();
            assert!(stream.read_u8().await.is_err());
        };
        let (result, ()) =
            tokio::join!(VncClient::connect(&connection, events_tx, cmd_rx), fixture);
        result.unwrap();
    })
    .await
    .expect("ordered input fixture timed out");
}

#[tokio::test]
async fn writer_reports_closed_transport_on_input() {
    let (stream, peer) = tokio::io::duplex(32);
    let (event_tx, _events) = crossbeam_channel::unbounded();
    let (commands, cmd_rx) = crossbeam_channel::bounded(1);
    let (_outbound, controls) = mpsc::channel(1);
    drop(peer);
    commands
        .send(VncCommand::KeyEvent {
            down: false,
            keysym: 97,
        })
        .unwrap();
    let error = run_writer(stream, &event_tx, cmd_rx, controls)
        .await
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::BrokenPipe
    );
    assert!(commands.send(VncCommand::Disconnect).is_err());
}
