use std::{process::Stdio, sync::Arc, time::Duration};
use tokio::{net::UnixListener, process::Command, sync::Notify, time::timeout};
use zbus::zvariant::OwnedObjectPath;

struct Bus;

#[zbus::interface(name = "org.freedesktop.DBus")]
impl Bus {
    fn hello(&self) -> &str {
        ":1.1"
    }
}

struct Machines(Arc<Notify>);

#[zbus::interface(name = "org.freedesktop.machine1.Manager")]
impl Machines {
    async fn get_machine(&self, _name: &str) -> OwnedObjectPath {
        self.0.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
async fn stop_during_machine_lookup_prevents_start() {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        timeout(Duration::from_secs(10), cancel_during_lookup(signal))
            .await
            .expect("client did not finish during machine lookup");
    }
}

async fn cancel_during_lookup(signal: i32) {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("bus");
    let listener = UnixListener::bind(&socket).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_lasper-guest-test-client"))
        .env(
            "DBUS_SYSTEM_BUS_ADDRESS",
            format!("unix:path={}", socket.display()),
        )
        .args(["exec", "--machine", "fixture", "--", "/bin/true"])
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let (stream, _) = listener.accept().await.unwrap();
    let queried = Arc::new(Notify::new());
    let _server = zbus::connection::Builder::unix_stream(stream)
        .server(zbus::Guid::generate())
        .unwrap()
        .p2p()
        .name("org.freedesktop.DBus")
        .unwrap()
        .name("org.freedesktop.machine1")
        .unwrap()
        .serve_at("/org/freedesktop/DBus", Bus)
        .unwrap()
        .serve_at("/org/freedesktop/machine1", Machines(Arc::clone(&queried)))
        .unwrap()
        .build()
        .await
        .unwrap();
    queried.notified().await;
    // The client has registered its handlers and is waiting for GetMachine.
    // No broker can receive Start until this query returns.
    assert_eq!(unsafe { libc::kill(child.id().unwrap() as i32, signal) }, 0);
    let output = child.wait_with_output().await.unwrap();
    assert_eq!(output.status.code(), Some(125));
    let diagnostic = String::from_utf8(output.stderr).unwrap();
    assert!(
        diagnostic.contains("cancelled before Start"),
        "{diagnostic}"
    );
}
