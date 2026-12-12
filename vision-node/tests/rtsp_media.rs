use apex_kinetic_vision_node::health::{HealthReporter, HealthStatus};
use apex_kinetic_vision_node::rtsp_media::{
    forward_one, forward_one_with_ack, ForwardError, Session,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn camera_fixture(packet: Vec<u8>) -> String {
    camera_fixture_with_delay(packet, None).await
}

async fn camera_fixture_with_delay(packet: Vec<u8>, delay: Option<std::time::Duration>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        for (cseq, response) in [
            "Content-Type: application/sdp\r\nContent-Length: 20\r\n\r\na=control:trackID=0\n"
                .to_string(),
            "Session: fixture-1\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
                .to_string(),
            "Session: fixture-1\r\n\r\n".to_string(),
        ]
        .iter()
        .enumerate()
        {
            let mut request = vec![0u8; 2048];
            let _ = stream.read(&mut request).await.unwrap();
            let reply = format!("RTSP/1.0 200 OK\r\nCSeq: {}\r\n{}", cseq + 1, response);
            stream.write_all(reply.as_bytes()).await.unwrap();
        }
        if let Some(delay) = delay {
            for byte in packet {
                if stream.write_all(&[byte]).await.is_err() {
                    break;
                }
                tokio::time::sleep(delay).await;
            }
        } else {
            stream.write_all(&packet).await.unwrap();
        }
    });
    format!("rtsp://127.0.0.1:{}/stream", address.port())
}

#[tokio::test]
async fn fixture_media_reaches_bounded_downstream_sink() {
    let mut packet = vec![b'$', 0, 0, 12];
    packet.extend_from_slice(&[0x80, 96, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]);
    let url = camera_fixture(packet.clone()).await;
    let mut session = Session::connect(&url).await.unwrap();
    let (mut sink, mut downstream) = tokio::io::duplex(128);
    let mut health = HealthReporter::new("vision-node", "fixture", 1);
    health.record_starting("camera");
    health.record_starting("nvr");
    assert_eq!(health.event(1).status, HealthStatus::Starting);
    assert!(forward_one(&mut session, &mut sink).await.is_ok());
    health.record_success("camera", "validated RTP media recent");
    health.record_success("nvr", "media forwarded over mTLS");
    assert_eq!(health.event(2).status, HealthStatus::Ready);
    let mut forwarded = vec![0; packet.len()];
    downstream.read_exact(&mut forwarded).await.unwrap();
    assert_eq!(forwarded, packet);
}

#[tokio::test]
async fn readiness_requires_receiver_acknowledgment() {
    let mut packet = vec![b'$', 0, 0, 12];
    packet.extend_from_slice(&[0x80, 96, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]);
    let url = camera_fixture(packet.clone()).await;
    let mut session = Session::connect(&url).await.unwrap();
    let (mut sender, mut receiver) = tokio::io::duplex(128);
    let response = tokio::spawn(async move {
        let mut forwarded = vec![0; packet.len()];
        receiver.read_exact(&mut forwarded).await.unwrap();
        assert_eq!(forwarded, packet);
        receiver.write_all(&[0x06]).await.unwrap();
    });
    assert!(forward_one_with_ack(&mut session, &mut sender)
        .await
        .is_ok());
    response.await.unwrap();

    let url = camera_fixture(vec![b'$', 0, 0, 12, 0x80, 96, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]).await;
    let mut session = Session::connect(&url).await.unwrap();
    let (mut sender, mut receiver) = tokio::io::duplex(128);
    tokio::spawn(async move {
        let mut forwarded = [0; 16];
        receiver.read_exact(&mut forwarded).await.unwrap();
        receiver.write_all(&[0x15]).await.unwrap();
    });
    assert!(matches!(
        forward_one_with_ack(&mut session, &mut sender).await,
        Err(ForwardError::Downstream(_))
    ));
}

#[tokio::test]
async fn malformed_media_is_rejected() {
    let url = camera_fixture(vec![b'$', 0, 0, 12, 0x40, 96, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]).await;
    let mut session = Session::connect(&url).await.unwrap();
    let (mut sink, _) = tokio::io::duplex(128);
    assert!(matches!(
        forward_one(&mut session, &mut sink).await,
        Err(ForwardError::Camera(_))
    ));
}

#[tokio::test]
async fn source_loss_and_slow_downstream_fail_closed() {
    let mut packet = vec![b'$', 0, 0, 12];
    packet.extend_from_slice(&[0x80, 96, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]);
    let url = camera_fixture(packet.clone()).await;
    let mut session = Session::connect(&url).await.unwrap();
    assert_eq!(session.next_packet().await.unwrap(), packet);
    assert!(session.next_packet().await.is_err());

    let url = camera_fixture(packet).await;
    let mut session = Session::connect(&url).await.unwrap();
    let (mut blocked, _reader) = tokio::io::duplex(1);
    assert!(matches!(
        forward_one(&mut session, &mut blocked).await,
        Err(ForwardError::Downstream(_))
    ));
}

#[tokio::test]
async fn credentials_are_refused_without_logging_url() {
    let error = match Session::connect("rtsp://secret:password@camera/stream").await {
        Ok(_) => panic!("accepted credentials"),
        Err(error) => error,
    };
    assert_eq!(error.to_string(), "rtsp_credentials_unsupported");
}

#[tokio::test]
async fn control_packets_do_not_count_as_media_and_structural_corruption_is_rejected() {
    let rtp = vec![b'$', 0, 0, 12, 0x80, 96, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1];
    let control = vec![b'$', 1, 0, 8, 0x80, 201, 0, 1, 0, 0, 0, 1];
    let mut mixed = control.clone();
    mixed.extend_from_slice(&rtp);
    let mut session = Session::connect(&camera_fixture(mixed).await)
        .await
        .unwrap();
    assert_eq!(session.next_packet().await.unwrap(), rtp);

    let mut session = Session::connect(&camera_fixture(control.repeat(65)).await)
        .await
        .unwrap();
    assert_eq!(
        session.next_packet().await.unwrap_err().to_string(),
        "camera_control_limit"
    );

    for flags in [0x81, 0x90, 0xa0] {
        let mut malformed = rtp.clone();
        malformed[4] = flags;
        let mut session = Session::connect(&camera_fixture(malformed).await)
            .await
            .unwrap();
        assert!(session.next_packet().await.is_err());
    }
}

#[tokio::test]
async fn trickling_camera_cannot_extend_the_frame_deadline() {
    let packet = vec![b'$', 0, 0, 12, 0x80, 96, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1];
    let url = camera_fixture_with_delay(packet, Some(std::time::Duration::from_millis(700))).await;
    let mut session = Session::connect(&url).await.unwrap();
    let result =
        tokio::time::timeout(std::time::Duration::from_secs(7), session.next_packet()).await;
    let error = result
        .expect("trickle bypassed the whole-frame deadline")
        .unwrap_err();
    assert_eq!(error.to_string(), "camera_media_timeout");
}
