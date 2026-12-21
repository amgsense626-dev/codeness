use super::*;

fn spawn_ca_server(slow_drip: bool) -> (std::net::SocketAddr, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut request = [0u8; 2048];
        let _ = stream.read(&mut request).unwrap();
        let body = b"synthetic-ca";
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .unwrap();
        stream.flush().unwrap();
        if slow_drip {
            for byte in body {
                thread::sleep(Duration::from_millis(50));
                if stream
                    .write_all(&[*byte])
                    .and_then(|_| stream.flush())
                    .is_err()
                {
                    return;
                }
            }
        } else {
            stream.write_all(body).unwrap();
        }
    });
    (address, server)
}

fn ca_paths(name: &str) -> (PathBuf, PathBuf) {
    let root = std::env::temp_dir();
    (
        root.join(format!("round7-{name}-system-{}.crt", std::process::id())),
        root.join(format!("round7-{name}-bundle-{}.crt", std::process::id())),
    )
}

#[test]
fn ca_download_total_deadline_covers_a_slow_drip_body() {
    let (address, server) = spawn_ca_server(true);
    let (system, output) = ca_paths("slow-ca");
    let _ = std::fs::remove_file(&output);
    let started = Instant::now();
    let accepted = download_ca_bundle_with_timeout(
        &format!("http://{address}"),
        &system,
        &output,
        Duration::from_millis(100),
    );
    let elapsed = started.elapsed();
    server.join().unwrap();

    assert!(!accepted);
    assert!(elapsed < Duration::from_millis(400), "elapsed={elapsed:?}");
    assert!(!output.exists());
}

#[test]
fn ca_download_total_deadline_keeps_the_fast_success_path() {
    let (address, server) = spawn_ca_server(false);
    let (system, output) = ca_paths("fast-ca");
    std::fs::write(&system, "synthetic-system").unwrap();
    let _ = std::fs::remove_file(&output);
    let accepted = download_ca_bundle_with_timeout(
        &format!("http://{address}"),
        &system,
        &output,
        Duration::from_secs(1),
    );
    server.join().unwrap();

    assert!(accepted);
    assert_eq!(
        std::fs::read_to_string(&output).unwrap(),
        "synthetic-system\nsynthetic-ca"
    );
    let _ = std::fs::remove_file(system);
    let _ = std::fs::remove_file(output);
}
