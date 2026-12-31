//! Moves an agent between two real `mielinctl daemon` processes.

use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Counts in a private global and in memory, and finishes after 1500 steps of 1 ms. It
/// fails if the two ever disagree.
const AGENT: &str = r#"
(module
  (memory 32)
  (global $n (mut i32) (i32.const 0))
  (func (export "mielin_step") (result i32)
    (if (i32.ne (i32.load (i32.const 1500000)) (global.get $n)) (then (unreachable)))
    (global.set $n (i32.add (global.get $n) (i32.const 1)))
    (i32.store (i32.const 1500000) (global.get $n))
    (if (result i32) (i32.eq (global.get $n) (i32.const 1500))
      (then (i32.const -1))
      (else (i32.const 1)))))
"#;

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("mielin-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Daemon {
    process: Child,
    control: SocketAddr,
    agents: SocketAddr,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn free_tcp() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.local_addr().expect("address")
}

fn free_udp() -> SocketAddr {
    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind");
    socket.local_addr().expect("address")
}

fn mielinctl(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mielinctl"));
    command
        .env_remove("MIELIN_DAEMON")
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home);
    command
}

impl Daemon {
    fn start(home: &Path, key: &Path) -> Self {
        let (control, agents) = (free_tcp(), free_udp());
        let process = mielinctl(home)
            .args(["daemon", "--listen", &free_udp().to_string()])
            .args(["--control-listen", &control.to_string()])
            .args(["--agent-listen", &agents.to_string()])
            .arg("--migration-key")
            .arg(key)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start daemon");
        let daemon = Self {
            process,
            control,
            agents,
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        while !daemon.agent(home, &["list"]).status.success() {
            assert!(Instant::now() < deadline, "daemon did not start");
            std::thread::sleep(Duration::from_millis(50));
        }
        daemon
    }

    fn agent(&self, home: &Path, args: &[&str]) -> Output {
        mielinctl(home)
            .args(["--output", "json", "agent"])
            .args(args)
            .args(["--daemon", &self.control.to_string()])
            .output()
            .expect("run mielinctl")
    }

    fn json(&self, home: &Path, args: &[&str]) -> serde_json::Value {
        let output = self.agent(home, args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("JSON output")
    }
}

#[test]
fn an_agent_outlives_the_daemon_it_was_started_on() {
    let dir = TempDir::new("live-migration");
    let home = dir.0.as_path();
    let (key, other_key) = (home.join("key"), home.join("other-key"));
    std::fs::write(&key, [7u8; 32]).expect("key");
    std::fs::write(&other_key, [8u8; 32]).expect("key");
    let wasm = home.join("agent.wasm");
    std::fs::write(&wasm, wat::parse_str(AGENT).expect("wat")).expect("module");

    let source = Daemon::start(home, &key);
    let target = Daemon::start(home, &key);
    let stranger = Daemon::start(home, &other_key);

    let deployed = source.json(home, &["deploy", &wasm.to_string_lossy()]);
    let id = deployed["id"].as_str().expect("id").to_string();

    // A node with another key gets nothing, and the agent carries on.
    let refused = source.agent(home, &["migrate", &id, &stranger.agents.to_string()]);
    assert!(!refused.status.success());
    let reason = String::from_utf8_lossy(&refused.stderr);
    assert!(reason.contains("same migration key"), "{reason}");
    let before = source.json(home, &["inspect", &id])["agents"][0].clone();
    assert_eq!(before["status"], "Running");

    source.json(home, &["migrate", &id, &target.agents.to_string()]);
    let left = source.json(home, &["list"]);
    assert_eq!(left["agents"].as_array().map(Vec::len), Some(0));
    drop(source);

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let agent = target.json(home, &["inspect", &id])["agents"][0].clone();
        let steps = agent["steps"].as_u64().expect("steps");
        assert!(steps > before["steps"].as_u64().expect("steps"), "{agent}");
        match agent["status"].as_str() {
            Some("Running") => assert!(Instant::now() < deadline, "too slow: {agent}"),
            Some("Finished") => {
                assert_eq!(steps, 1500);
                break;
            }
            _ => panic!("{agent}"),
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
