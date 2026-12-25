use serde_json::{Value, json};

use super::{Snapshot, State, Ticket};

const NOW: u64 = 1_767_225_900; // 2026-01-01T00:05:00Z

fn config() -> Value {
    json!({"external-controller":"127.0.0.1:9090", "secret":"",
        "proxy-providers":{"primary":{"health-check":{"url":"https://example.test/generate_204"}}},
        "proxy-groups":[
        {"name":"PROXY","type":"select","proxies":["WRT-AUTO","Alpha","Beta","Gamma"]},
        {"name":"WRT-AUTO","type":"select","use":["primary"]}
    ]})
}

fn outer(now: &str) -> Value {
    json!({"name":"PROXY","type":"Selector","now":now,
        "all":["WRT-AUTO","Alpha","Beta","Gamma"]})
}

fn inner(now: &str) -> Value {
    json!({"name":"WRT-AUTO","type":"Selector","now":now,
        "all":["Alpha","Beta","Gamma"]})
}

const TARGET: &str = "https://example.test/generate_204";

fn node(name: &str, kind: &str, delay: u64, date: &str) -> Value {
    json!({"name":name,"id":"00000000-0000-4000-8000-000000000001",
        "type":kind,"server":"192.0.2.1","port":443,
        "alive":true,"history":[{"delay":delay,"time":date}],
        "extra":{(TARGET):{"alive":true,"history":[{"delay":delay,"time":date}]}}})
}

fn provider() -> Value {
    json!({"name":"primary","updatedAt":"2026-01-01T00:00:00Z",
    "testUrl":"https://example.test/generate_204","proxies":[
        node("Alpha","Vmess",70,"2026-01-01T00:04:00Z"),
        node("Beta","Trojan",90,"2026-01-01T00:04:00Z"),
        node("Gamma","Vmess",35,"2026-01-01T00:04:00Z")
    ]})
}

fn snapshot(config: &Value, outer: &Value, inner: &Value, provider: &Value) -> Snapshot {
    Snapshot::from_values(config, outer, inner, provider).expect("valid automatic route")
}

#[test]
fn stale_and_unhealthy_cache_never_become_failover_candidates() {
    let mut subscription = provider();
    subscription["proxies"][1]["extra"][TARGET]["history"][0]["time"] =
        json!("2025-12-31T23:20:00Z");
    subscription["proxies"][2]["extra"][TARGET]["alive"] = json!(false);
    let current = snapshot(
        &config(),
        &outer("WRT-AUTO"),
        &inner("Alpha"),
        &subscription,
    );
    assert!(current.candidates(NOW, &State::default()).is_empty());
}

#[test]
fn shorter_provider_schedule_expires_after_one_period_plus_grace() {
    let mut settings = config();
    settings["proxy-providers"]["primary"]["health-check"]["interval"] = json!(300);
    let current = snapshot(&settings, &outer("WRT-AUTO"), &inner("Alpha"), &provider());
    assert_eq!(
        current.candidates(NOW + 540, &State::default()),
        ["Beta", "Gamma"]
    );
    assert!(current.candidates(NOW + 541, &State::default()).is_empty());
}

#[test]
fn healthy_failover_prefers_a_different_protocol_over_the_fastest_same_protocol() {
    let current = snapshot(&config(), &outer("WRT-AUTO"), &inner("Alpha"), &provider());
    assert_eq!(
        current.candidates(NOW, &State::default()),
        vec!["Beta", "Gamma"]
    );
}

#[test]
fn a_different_target_cannot_validate_a_candidate_or_invalidate_a_ticket() {
    let mut subscription = provider();
    let original = snapshot(
        &config(),
        &outer("WRT-AUTO"),
        &inner("Alpha"),
        &subscription,
    );
    let target = subscription["testUrl"].as_str().unwrap().to_owned();
    subscription["proxies"][1]["extra"] = json!({
        "https://unrelated.example.test": {"alive":true,"history":[{"delay":1,"time":"2026-01-01T00:04:00Z"}]}
    });
    subscription["proxies"][2]["extra"][&target] = json!({
        "alive":false,"history":[{"delay":0,"time":"2026-01-01T00:04:00Z"}]
    });
    let fresh = snapshot(
        &config(),
        &outer("WRT-AUTO"),
        &inner("Alpha"),
        &subscription,
    );
    assert!(Ticket::from_snapshot(original).matches(&fresh, "Alpha"));
    assert!(fresh.candidates(NOW, &State::default()).is_empty());
}

#[test]
fn recent_success_ratio_outranks_raw_latency_for_same_protocol() {
    let mut subscription = provider();
    subscription["proxies"][2]["type"] = json!("Trojan");
    subscription["proxies"][1]["extra"][TARGET]["history"] = json!([
        {"time":"2026-01-01T00:02:00Z","delay":0},
        {"time":"2026-01-01T00:04:00Z","delay":10}
    ]);
    subscription["proxies"][2]["extra"][TARGET]["history"] = json!([
        {"time":"2026-01-01T00:01:00Z","delay":0},
        {"time":"2026-01-01T00:02:00Z","delay":100},
        {"time":"2026-01-01T00:04:00Z","delay":110}
    ]);
    let current = snapshot(
        &config(),
        &outer("WRT-AUTO"),
        &inner("Alpha"),
        &subscription,
    );
    assert_eq!(
        current.candidates(NOW, &State::default()),
        vec!["Gamma", "Beta"]
    );
}

#[test]
fn cooldown_excludes_failed_candidate_without_polluting_the_new_generation() {
    let current = snapshot(&config(), &outer("WRT-AUTO"), &inner("Alpha"), &provider());
    let mut state = State::default();
    state.cool(&current.generation, "Beta", NOW);
    assert_eq!(current.candidates(NOW + 599, &state), vec!["Gamma"]);
    assert_eq!(current.candidates(NOW + 600, &state), vec!["Beta", "Gamma"]);
    let mut replacement = provider();
    replacement["updatedAt"] = json!("2026-01-01T00:04:30Z");
    replacement["proxies"][1]["server"] = json!("192.0.2.2");
    for entry in replacement["proxies"].as_array_mut().unwrap() {
        entry["extra"][TARGET]["history"][0]["time"] = json!("2026-01-01T00:04:45Z");
    }
    let replaced = snapshot(&config(), &outer("WRT-AUTO"), &inner("Alpha"), &replacement);
    assert_eq!(replaced.candidates(NOW + 1, &state), vec!["Beta", "Gamma"]);
}

#[test]
fn manual_choice_and_changed_provider_identity_reject_old_ticket() {
    let original = snapshot(&config(), &outer("WRT-AUTO"), &inner("Alpha"), &provider());
    let ticket = Ticket::from_snapshot(original);
    assert!(
        Snapshot::from_values(&config(), &outer("Beta"), &inner("Alpha"), &provider()).is_none()
    );
    let mut replacement = provider();
    replacement["proxies"][0]["id"] = json!("00000000-0000-4000-8000-000000000002");
    let changed = snapshot(&config(), &outer("WRT-AUTO"), &inner("Alpha"), &replacement);
    assert!(!ticket.matches(&changed, "Alpha"));
    let different_member = snapshot(&config(), &outer("WRT-AUTO"), &inner("Gamma"), &provider());
    assert!(!ticket.matches(&different_member, "Alpha"));
}

#[test]
fn controller_selector_without_fixed_field_is_valid_and_no_member_is_not() {
    assert!(
        Snapshot::from_values(&config(), &outer("WRT-AUTO"), &inner("Alpha"), &provider())
            .is_some()
    );
    let mut missing = inner("Alpha");
    missing["all"] = json!(["Beta", "Gamma"]);
    assert!(Snapshot::from_values(&config(), &outer("WRT-AUTO"), &missing, &provider()).is_none());
}

#[test]
fn wrong_primary_test_url_cannot_reuse_a_different_health_cache() {
    let mut subscription = provider();
    subscription["testUrl"] = json!("https://another.example.test/generate_204");
    assert!(
        Snapshot::from_values(
            &config(),
            &outer("WRT-AUTO"),
            &inner("Alpha"),
            &subscription
        )
        .is_none()
    );
}

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread;

type Selections = (String, String, Vec<String>);

struct Service {
    root: PathBuf,
    port: u16,
    running: Arc<AtomicBool>,
    route: Arc<Mutex<Selections>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Service {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let root = std::env::temp_dir().join(format!("wrt-routing-{}-{port}", std::process::id()));
        fs::create_dir_all(root.join("var/run/wrt-proxy")).unwrap();
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::write(root.join("etc/wrt-proxy-routing"), b"1").unwrap();
        let mut settings = config();
        settings["external-controller"] = json!(format!("127.0.0.1:{port}"));
        fs::write(
            root.join("var/run/wrt-proxy/config.json"),
            serde_json::to_vec(&settings).unwrap(),
        )
        .unwrap();
        let route = Arc::new(Mutex::new(("WRT-AUTO".into(), "Alpha".into(), Vec::new())));
        let running = Arc::new(AtomicBool::new(true));
        let shared = Arc::clone(&route);
        let alive = Arc::clone(&running);
        let worker = thread::spawn(move || {
            for stream in listener.incoming() {
                if !alive.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok(stream) = stream {
                    serve(stream, &shared);
                }
            }
        });
        Self {
            root,
            port,
            running,
            route,
            worker: Some(worker),
        }
    }
}

fn serve(mut socket: TcpStream, route: &Mutex<Selections>) {
    let mut input = BufReader::new(socket.try_clone().unwrap());
    let mut request = String::new();
    input.read_line(&mut request).unwrap();
    let mut length = 0;
    loop {
        let mut header = String::new();
        input.read_line(&mut header).unwrap();
        if header == "\r\n" || header.is_empty() {
            break;
        }
        if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    input.read_exact(&mut body).unwrap();
    let mut state = route.lock().unwrap();
    let response = match request
        .split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["GET", "/proxies/PROXY"] => outer(&state.0),
        ["GET", "/proxies/WRT-AUTO"] => inner(&state.1),
        ["GET", "/providers/proxies/primary"] => {
            let mut data = provider();
            for entry in data["proxies"].as_array_mut().unwrap() {
                let timestamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs();
                let date = crate::core::time::local_time(timestamp, c"%Y-%m-%dT%H:%M:%S").unwrap();
                let offset = crate::core::time::local_time(timestamp, c"%z").unwrap();
                entry["extra"][TARGET]["history"][0]["time"] = json!(format!(
                    "{}{}{}:{}",
                    date,
                    &offset[..1],
                    &offset[1..3],
                    &offset[3..]
                ));
            }
            data
        }
        ["PUT", "/proxies/WRT-AUTO"] => {
            let name = serde_json::from_slice::<Value>(&body).unwrap()["name"]
                .as_str()
                .unwrap()
                .to_owned();
            state.1 = name.clone();
            state.2.push(name);
            json!({})
        }
        other => panic!("unexpected controller request: {other:?}"),
    };
    let response = serde_json::to_vec(&response).unwrap();
    write!(
        socket,
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        response.len()
    )
    .unwrap();
    socket.write_all(&response).unwrap();
}

impl Drop for Service {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        self.worker.take().unwrap().join().unwrap();
        fs::remove_dir_all(&self.root).unwrap();
    }
}

#[test]
fn disabled_route_does_not_contact_controller() {
    let service = Service::new();
    fs::remove_file(service.root.join("etc/wrt-proxy-routing")).unwrap();
    assert!(super::begin(&service.root).is_none());
    assert!(service.route.lock().unwrap().2.is_empty());
}

#[test]
fn failed_candidates_restore_original_without_overwriting_manual_selection() {
    let service = Service::new();
    let ticket = super::begin(&service.root).expect("active route");
    super::failover(&service.root, ticket, || false);
    let route = service.route.lock().unwrap();
    assert_eq!(route.1, "Alpha");
    assert_eq!(route.2, ["Beta", "Gamma", "Alpha"]);
}

#[test]
fn manual_switch_between_begin_and_failover_prevents_any_inner_write() {
    let service = Service::new();
    let ticket = super::begin(&service.root).expect("active route");
    service.route.lock().unwrap().0 = "Beta".into();
    super::failover(&service.root, ticket, || {
        panic!("manual route must not be verified")
    });
    assert!(service.route.lock().unwrap().2.is_empty());
}

#[test]
fn startup_after_failed_connectivity_does_not_trust_current_cached_alive() {
    let service = Service::new();
    let api = crate::core::nodes::Controller::from_config(
        &service.root.join("var/run/wrt-proxy/config.json"),
    )
    .unwrap();
    assert!(super::seed(&api).unwrap());
    assert_ne!(service.route.lock().unwrap().1, "Alpha");
    service.route.lock().unwrap().0 = "Alpha".into();
    assert!(!super::seed(&api).unwrap());
}

#[test]
fn first_candidate_failure_then_success_cools_both_failed_outlets() {
    let service = Service::new();
    let ticket = super::begin(&service.root).unwrap();
    super::failover(&service.root, ticket, || {
        service.route.lock().unwrap().1 == "Gamma"
    });
    assert_eq!(service.route.lock().unwrap().2, ["Beta", "Gamma"]);
    let next = super::begin(&service.root).unwrap();
    super::failover(&service.root, next, || {
        panic!("both alternatives should be cooling")
    });
    assert_eq!(service.route.lock().unwrap().1, "Gamma");
}

#[test]
fn manual_override_during_verification_prevents_retry_or_rollback() {
    let service = Service::new();
    let ticket = super::begin(&service.root).unwrap();
    super::failover(&service.root, ticket, || {
        service.route.lock().unwrap().0 = "Gamma".into();
        false
    });
    let route = service.route.lock().unwrap();
    assert_eq!(route.0, "Gamma");
    assert_eq!(route.2, ["Beta"]);
}
