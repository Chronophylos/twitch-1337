//! Exercise startup cancellation in a separate process with no live Twitch credentials.
#![cfg(unix)]

use std::time::Duration;

use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::time::timeout;

#[tokio::test]
async fn sigterm_stops_stalled_twitch_login() {
    let dir = tempfile::tempdir().unwrap();
    #[expect(clippy::disallowed_methods, reason = "seed disposable startup config")]
    std::fs::write(
        dir.path().join("config.toml"),
        include_str!("../config.toml.example"),
    )
    .unwrap();
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut bot = Command::new(env!("CARGO_BIN_EXE_twitch-1337"))
        .env_clear()
        .env("DATA_DIR", dir.path())
        .env(
            "HTTPS_PROXY",
            format!("http://{}", proxy.local_addr().unwrap()),
        )
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    // Hold the tunnel open without replying so login cannot finish before SIGTERM.
    let mut request = String::new();
    let _tunnel = timeout(Duration::from_secs(5), async {
        let (stream, _) = proxy.accept().await.unwrap();
        let mut tunnel = BufReader::new(stream);
        tunnel.read_line(&mut request).await.unwrap();
        tunnel
    })
    .await
    .expect("bot did not reach Twitch authentication");
    assert!(
        request.starts_with("CONNECT id.twitch.tv:443 "),
        "{request}"
    );

    let status = Command::new("kill")
        .arg("-TERM")
        .arg(bot.id().unwrap().to_string())
        .status()
        .await
        .unwrap();
    assert!(status.success());
    let exit = timeout(Duration::from_secs(5), bot.wait())
        .await
        .expect("SIGTERM left the bot waiting on login")
        .unwrap();
    assert!(exit.success(), "unclean shutdown: {exit}");
}
