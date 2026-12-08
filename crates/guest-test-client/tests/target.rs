use super::*;

struct Manager;
#[zbus::interface(name = "org.freedesktop.systemd1.Manager")]
impl Manager {
    fn get_unit(&self, name: &str) -> zbus::fdo::Result<OwnedObjectPath> {
        let path = match name {
            "fixture.scope" => "/org/freedesktop/systemd1/unit/fixture_scope",
            "fixture.service" => "/org/freedesktop/systemd1/unit/fixture_service",
            _ => return Err(zbus::fdo::Error::Failed("unexpected hosting unit".into())),
        };
        Ok(OwnedObjectPath::try_from(path).unwrap())
    }
}
struct Scope;
#[zbus::interface(name = "org.freedesktop.systemd1.Scope")]
impl Scope {
    #[zbus(property)]
    fn control_group(&self) -> &str {
        "/machine.slice/fixture.scope"
    }
}
struct Service;
#[zbus::interface(name = "org.freedesktop.systemd1.Service")]
impl Service {
    #[zbus(property)]
    fn control_group(&self) -> &str {
        "/machine.slice/fixture.service"
    }
}

#[tokio::test]
async fn control_group_uses_the_hosting_units_type_specific_interface() {
    timeout(QUERY_TIMEOUT, async {
        // Exercise the actual GetUnit + Properties.Get wire requests. The
        // fixture exposes ControlGroup only on its real systemd interface;
        // querying generic Unit must fail, just as it does on a host.
        let (server, client) = tokio::net::UnixStream::pair().unwrap();
        let server = zbus::connection::Builder::unix_stream(server)
            .server(zbus::Guid::generate())
            .unwrap()
            .p2p()
            .serve_at("/org/freedesktop/systemd1", Manager)
            .unwrap()
            .serve_at("/org/freedesktop/systemd1/unit/fixture_scope", Scope)
            .unwrap()
            .serve_at("/org/freedesktop/systemd1/unit/fixture_service", Service)
            .unwrap()
            .name(SYSTEMD)
            .unwrap()
            .build();
        let client = zbus::connection::Builder::unix_stream(client).p2p().build();
        let (server, client) = tokio::try_join!(server, client).unwrap();
        let source = HostMachines(client);
        assert_eq!(
            source.control_group("fixture.scope").await.unwrap(),
            PathBuf::from("/machine.slice/fixture.scope")
        );
        assert_eq!(
            source.control_group("fixture.service").await.unwrap(),
            PathBuf::from("/machine.slice/fixture.service")
        );
        assert_eq!(
            source
                .control_group("fixture.slice")
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        drop(server);
    })
    .await
    .expect("host cgroup D-Bus fixture timed out");
}
