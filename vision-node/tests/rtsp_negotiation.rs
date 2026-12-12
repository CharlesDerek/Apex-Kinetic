use apex_kinetic_vision_node::rtsp_media::Session;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn fixture(
    sdp: &str,
    describe_headers: &str,
    setup_headers: &str,
) -> (String, tokio::task::JoinHandle<Vec<String>>) {
    fixture_on("127.0.0.1:0", sdp, describe_headers, setup_headers).await
}

async fn fixture_on(
    address: &str,
    sdp: &str,
    describe_headers: &str,
    setup_headers: &str,
) -> (String, tokio::task::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind(address).await.unwrap();
    let address = listener.local_addr().unwrap();
    let base = format!("rtsp://{address}");
    let sdp = sdp.replace("{AUTHORITY}", &address.to_string());
    let describe_headers = describe_headers
        .replace("{BASE}", &base)
        .replace("{AUTHORITY}", &address.to_string());
    let setup_headers = setup_headers.to_string();
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut requests = Vec::new();
        for sequence in 1..=3 {
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                if socket.read(&mut byte).await.unwrap_or(0) == 0 {
                    return requests;
                }
                request.push(byte[0]);
            }
            requests.push(String::from_utf8(request).unwrap());
            let response = match sequence {
                1 => format!("RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Length: {}\r\n{describe_headers}\r\n{sdp}", sdp.len()),
                2 => format!("RTSP/1.0 200 OK\r\nCSeq: 2\r\n{setup_headers}\r\n"),
                _ => "RTSP/1.0 200 OK\r\nCSeq: 3\r\n\r\n".to_string(),
            };
            if socket.write_all(response.as_bytes()).await.is_err() {
                return requests;
            }
        }
        requests
    });
    (format!("{base}/entry"), task)
}
const SETUP: &str = "Session: fixture-1\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n";

#[tokio::test]
async fn aggregate_control_uses_media_track_and_describe_base() {
    let sdp = "v=0\r\na=control:*\r\nm=audio 0 RTP/AVP 0\r\na=control:audio\r\nm=video 0 RTP/AVP 96\r\na=control:trackID=1\r\n";
    let (url, server) = fixture(sdp, "Content-Base: {BASE}/camera/\r\n", SETUP).await;
    let _session = Session::connect(&url).await.unwrap();
    let requests = server.await.unwrap();
    let base = url.strip_suffix("/entry").unwrap();
    assert!(requests[1].starts_with(&format!("SETUP {base}/camera/trackID=1 RTSP/1.0\r\n")));
    assert!(requests[2].starts_with(&format!("PLAY {base}/camera/ RTSP/1.0\r\n")));
}

#[tokio::test]
async fn nonaggregate_relative_track_controls_play_and_accepts_case_insensitive_session() {
    let setup =
        "sEsSiOn: camera_a.b+c;timeout=60\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n";
    let (url, server) = fixture(
        "m=video 0 RTP/AVP 96\na=control:../track\n",
        "Content-Location: /camera/description\r\n",
        setup,
    )
    .await;
    let _session = Session::connect(&url).await.unwrap();
    let requests = server.await.unwrap();
    let base = url.strip_suffix("/entry").unwrap();
    assert!(requests[1].starts_with(&format!("SETUP {base}/track RTSP/1.0\r\n")));
    assert!(requests[2].starts_with(&format!("PLAY {base}/track RTSP/1.0\r\n")));
    assert!(requests[2].contains("Session: camera_a.b+c\r\n"));
}

#[tokio::test]
async fn rejects_ambiguous_framing_and_inexact_transport_before_media() {
    for (description, setup) in [
        ("cseq: 99\r\n", SETUP.to_string()),
        ("Content-Length: 0\r\n", SETUP.to_string()),
        ("", SETUP.replace("0-1", "0-10")),
        ("", SETUP.replace("0-1", "0-1;interleaved=2-3")),
        ("", format!("{SETUP}SESSION: another\r\n")),
    ] {
        let (url, server) = fixture("a=control:track\n", description, &setup).await;
        assert!(
            Session::connect(&url).await.is_err(),
            "accepted {description:?} {setup:?}"
        );
        server.await.unwrap();
    }
}

#[tokio::test]
async fn rejects_foreign_or_whitespace_control_uris() {
    for control in [
        "rtsp://another.invalid/video",
        "track with spaces",
        "track\tname",
    ] {
        let (url, server) = fixture(
            &format!("m=video 0 RTP/AVP 96\na=control:{control}\n"),
            "",
            SETUP,
        )
        .await;
        assert!(Session::connect(&url).await.is_err());
        assert_eq!(server.await.unwrap().len(), 1);
    }
    assert!(Session::connect("rtsp://camera.invalid/a b").await.is_err());
}

#[tokio::test]
async fn rejects_userinfo_in_controls_and_response_bases_before_setup() {
    for control in [
        "rtsp://user:secret@{AUTHORITY}/video",
        "rtsp://user@{AUTHORITY}/video",
        "//user:secret@{AUTHORITY}/video",
    ] {
        let (url, server) = fixture(
            &format!("m=video 0 RTP/AVP 96\na=control:{control}\n"),
            "",
            SETUP,
        )
        .await;
        assert!(Session::connect(&url).await.is_err());
        assert_eq!(server.await.unwrap().len(), 1);
    }
    for header in ["Content-Base", "Content-Location"] {
        let (url, server) = fixture(
            "m=video 0 RTP/AVP 96\na=control:track\n",
            &format!("{header}: rtsp://user:secret@{{AUTHORITY}}/camera/\r\n"),
            SETUP,
        )
        .await;
        assert!(Session::connect(&url).await.is_err());
        assert_eq!(server.await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn accepts_protocol_relative_controls_on_the_connected_authority() {
    let (url, server) = fixture(
        "m=video 0 RTP/AVP 96\na=control://{AUTHORITY}/camera/video\n",
        "",
        SETUP,
    )
    .await;
    let _session = Session::connect(&url).await.unwrap();
    let requests = server.await.unwrap();
    let base = url.strip_suffix("/entry").unwrap();
    assert!(requests[1].starts_with(&format!("SETUP {base}/camera/video RTSP/1.0\r\n")));
    assert!(requests[2].starts_with(&format!("PLAY {base}/camera/video RTSP/1.0\r\n")));
}

#[tokio::test]
async fn ipv6_camera_authority_remains_bracketed_in_every_request() {
    let (url, server) = fixture_on(
        "[::1]:0",
        "m=video 0 RTP/AVP 96\na=control:track?mode=live\n",
        "Content-Base: {BASE}/camera/\r\n",
        SETUP,
    )
    .await;
    let session = Session::connect(&url).await;
    if session.is_err() {
        server.abort();
        panic!("valid IPv6 camera URL rejected: {:?}", session.err());
    }
    let requests = server.await.unwrap();
    let base = url.strip_suffix("/entry").unwrap();
    assert!(requests[0].starts_with(&format!("DESCRIBE {url} RTSP/1.0\r\n")));
    assert!(requests[1].starts_with(&format!("SETUP {base}/camera/track?mode=live RTSP/1.0\r\n")));
    assert!(requests[2].starts_with(&format!("PLAY {base}/camera/track?mode=live RTSP/1.0\r\n")));
}

#[tokio::test]
async fn source_fragment_is_rejected_before_connecting() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let connect = Session::connect(&format!("rtsp://{address}/camera#fragment")).await;
    assert!(connect.is_err());
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), listener.accept())
            .await
            .is_err()
    );
}
