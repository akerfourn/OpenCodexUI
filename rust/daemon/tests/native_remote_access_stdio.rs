use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::oneshot;

#[path = "support/application.rs"]
mod application;
use application::{Application, TemporaryProfile};

#[test]
fn test_remote_access_should_require_native_desktop_startup() {
    let profile = TemporaryProfile::new();
    let mut daemon = Application::spawn(&profile.0, &[]);
    assert_eq!(daemon.receive()["ok"], true);
    daemon.request(2, json!({"type":"remoteAccess.read"}));
    let reply = daemon.receive();
    assert_eq!(reply["ok"], false, "{reply}");
    assert_eq!(
        reply["message"],
        "Remote access is unavailable in this backend."
    );
    daemon.expect_clean_shutdown();
}

#[test]
fn test_remote_access_should_pair_only_after_confirmation_and_revoke_the_active_socket() {
    let profile = TemporaryProfile::new();
    let database = profile.0.join("relay.sqlite");
    let mut relay = Relay::start(&database, None);
    let alice = Browser::new(&relay.origin, &database, "alice");
    let bob = Browser::new(&relay.origin, &database, "bob");
    let mut daemon = boot(&profile);

    let pending = request(
        &mut daemon,
        2,
        json!({
            "type":"remoteAccess.begin","relayUrl":relay.origin,"label":"Studio"
        }),
    );
    let code = pending["pending"]["userCode"].as_str().unwrap();
    assert_eq!(pending["pending"]["account"], Value::Null);
    assert_eq!(pending["pending"].as_object().unwrap().len(), 4);
    assert_eq!(alice.preview(code), json!({"label":"Studio"}));
    assert_eq!(
        alice.approve(code, &bob.origin.replace("127.0.0.1", "localhost")),
        401
    );
    assert_eq!(alice.approve(code, &relay.origin), 204);
    assert_eq!(bob.approve(code, &relay.origin), 404);
    assert_eq!(
        alice.instances(),
        json!([]),
        "The desktop has not activated access."
    );

    let confirmed = request(&mut daemon, 3, json!({"type":"remoteAccess.read"}));
    assert_eq!(confirmed["pending"]["account"], "alice");
    request(
        &mut daemon,
        4,
        json!({"type":"remoteAccess.activate","enabled":false}),
    );
    let online = wait_for(|| alice.online().then(|| alice.instances()));
    assert_eq!(online[0]["label"], "Studio");
    assert_eq!(bob.instances(), json!([]));
    let id = online[0]["id"].as_str().unwrap();
    assert_eq!(
        bob.revoke(id),
        404,
        "The device belongs to another account."
    );
    assert!(alice.online());
    assert_eq!(alice.revoke(id), 204);
    let mut id = 4;
    wait_for(|| {
        id += 1;
        (request(&mut daemon, id, json!({"type":"remoteAccess.read"}))["connection"] == "revoked")
            .then_some(())
    });
    assert_eq!(alice.instances(), json!([]));
    let forgotten = request(&mut daemon, id + 1, json!({"type":"remoteAccess.unpair"}));
    assert_eq!(forgotten["paired"], Value::Null);
    daemon.expect_clean_shutdown();
    relay.stop();
}

#[test]
fn test_remote_access_should_restore_pairing_and_respect_connection_at_launch() {
    let profile = TemporaryProfile::new();
    let database = profile.0.join("relay.sqlite");
    let mut relay = Relay::start(&database, None);
    let owner = Browser::new(&relay.origin, &database, "owner");
    let mut daemon = boot(&profile);
    let pending = request(
        &mut daemon,
        2,
        json!({
            "type":"remoteAccess.begin","relayUrl":relay.origin,"label":"Laptop"
        }),
    );
    let code = pending["pending"]["userCode"].as_str().unwrap();
    assert_eq!(owner.approve(code, &relay.origin), 204);
    assert_eq!(
        request(&mut daemon, 3, json!({"type":"remoteAccess.read"}))["pending"]["account"],
        "owner"
    );
    request(
        &mut daemon,
        4,
        json!({"type":"remoteAccess.activate","enabled":false}),
    );
    let id = wait_for(|| owner.online().then(|| owner.instances()[0]["id"].clone()));
    daemon.expect_clean_shutdown();
    wait_for(|| (!owner.online()).then_some(()));

    let mut reopened = boot(&profile);
    let paused = request(&mut reopened, 2, json!({"type":"remoteAccess.read"}));
    assert_eq!(paused["connection"], "disconnected");
    assert_eq!(paused["paired"]["autoConnect"], false);
    request(
        &mut reopened,
        3,
        json!({"type":"remoteAccess.autoConnect","enabled":true}),
    );
    reopened.expect_clean_shutdown();

    let mut automatic = boot(&profile);
    wait_for(|| owner.online().then_some(()));
    assert_eq!(owner.instances()[0]["id"], id);
    let address = relay.address;
    relay.stop();
    let mut next = 1;
    wait_for(|| {
        next += 1;
        let state = request(&mut automatic, next, json!({"type":"remoteAccess.read"}));
        (state["connection"] == "reconnecting").then_some(())
    });
    let _restarted_relay = Relay::start(&database, Some(address));
    wait_for(|| owner.online().then_some(()));
    assert_eq!(owner.instances()[0]["id"], id);
    request(
        &mut automatic,
        next + 1,
        json!({"type":"remoteAccess.disconnect"}),
    );
    wait_for(|| (!owner.online()).then_some(()));
    automatic.expect_clean_shutdown();
}

/// Starts the daemon in the same native mode used by Electron.
fn boot(profile: &TemporaryProfile) -> Application {
    let app = Application::spawn_with_startup(&profile.0, &[], true);
    assert_eq!(app.receive()["ok"], true);
    app
}

/// Reads the response to a local IPC request while ignoring unrelated application notices.
fn request(app: &mut Application, id: u64, payload: Value) -> Value {
    app.request(id, payload);
    loop {
        let frame = app.receive();
        if frame["id"] == id {
            assert_eq!(frame["ok"], true, "{frame}");
            return frame["result"].clone();
        }
    }
}

/// Waits for an observable socket transition rather than assuming a startup delay.
fn wait_for<T>(mut poll: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(value) = poll() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "Expected a remote access state transition."
        );
        thread::sleep(Duration::from_millis(20));
    }
}

struct Relay {
    address: SocketAddr,
    origin: String,
    server: Option<(oneshot::Sender<()>, JoinHandle<()>)>,
}

impl Relay {
    /// Runs the real relay routes on a private loopback port with a temporary database.
    fn start(database: &Path, address: Option<SocketAddr>) -> Self {
        let address = address.unwrap_or_else(|| "127.0.0.1:0".parse().unwrap());
        let listener = TcpListener::bind(address).unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let origin = format!("http://{address}");
        let router = opencodex_relay::router(database, &origin).unwrap();
        let (stop, cancelled) = oneshot::channel();
        let thread = thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let socket = tokio::net::TcpListener::from_std(listener).unwrap();
                tokio::select! {
                    _ = cancelled => {},
                    result = axum::serve(socket, router) => result.unwrap(),
                }
            });
        });
        Self {
            address,
            origin,
            server: Some((stop, thread)),
        }
    }

    /// Stops HTTP and WebSocket traffic before reopening the same persisted relay.
    fn stop(&mut self) {
        if let Some((stop, server)) = self.server.take() {
            let _ = stop.send(());
            server.join().unwrap();
        }
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Browser {
    origin: String,
    cookie: String,
    agent: ureq::Agent,
}

impl Browser {
    /// Opens a browser session with an isolated, locally provisioned account.
    fn new(origin: &str, database: &Path, name: &str) -> Self {
        let key = opencodex_relay::create_account(database, name).unwrap();
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(2)))
            .build()
            .into();
        let response = agent
            .post(format!("{origin}/api/v1/session"))
            .header("Origin", origin)
            .header("Content-Type", "application/json")
            .send(json!({"name":name,"accessKey":key}).to_string().as_bytes())
            .unwrap();
        assert_eq!(response.status().as_u16(), 204);
        let cookie = response
            .headers()
            .get("Set-Cookie")
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        Self {
            origin: origin.to_owned(),
            cookie,
            agent,
        }
    }

    /// Reads the device name for the confirmation page.
    fn preview(&self, user_code: &str) -> Value {
        let mut response = self
            .agent
            .post(format!("{}/api/v1/approve/preview", self.origin))
            .header("Cookie", &self.cookie)
            .header("Origin", &self.origin)
            .header("Content-Type", "application/json")
            .send(json!({"userCode":user_code}).to_string().as_bytes())
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        serde_json::from_slice(&response.body_mut().read_to_vec().unwrap()).unwrap()
    }

    /// Approves a code using an explicit request origin for the boundary test.
    fn approve(&self, user_code: &str, origin: &str) -> u16 {
        self.agent
            .post(format!("{}/api/v1/approve", self.origin))
            .header("Cookie", &self.cookie)
            .header("Origin", origin)
            .header("Content-Type", "application/json")
            .send(json!({"userCode":user_code}).to_string().as_bytes())
            .unwrap()
            .status()
            .as_u16()
    }

    /// Reads the current account's paired devices with its own browser cookie.
    fn instances(&self) -> Value {
        let mut response = self
            .agent
            .get(format!("{}/api/v1/instances", self.origin))
            .header("Cookie", &self.cookie)
            .call()
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        serde_json::from_slice(&response.body_mut().read_to_vec().unwrap()).unwrap()
    }

    /// Reports whether the first test device has an authenticated socket.
    fn online(&self) -> bool {
        self.instances()[0]["online"] == true
    }

    /// Requests revocation with the current browser session.
    fn revoke(&self, instance_id: &str) -> u16 {
        self.agent
            .delete(format!("{}/api/v1/instances/{instance_id}", self.origin))
            .header("Cookie", &self.cookie)
            .header("Origin", &self.origin)
            .call()
            .unwrap()
            .status()
            .as_u16()
    }
}
