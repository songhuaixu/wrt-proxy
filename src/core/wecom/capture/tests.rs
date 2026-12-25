use super::*;
use std::os::unix::fs::PermissionsExt;

#[test]
fn private_history_keeps_whole_recent_records_and_filters_by_event_or_time() {
    let root = std::env::temp_dir().join(format!("wrt-capture-{}", std::process::id()));
    let path = root.join(PATH);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let payload = "x".repeat(3300);
    for at in 100..200 {
        append(
            &root,
            &json!({"id":format!("fault-3-{at}"), "at":at,"sample":payload}),
        )
        .unwrap();
    }
    let meta = path.metadata().unwrap();
    assert_eq!(meta.permissions().mode() & 0o077, 0);
    assert!(meta.len() <= LIMIT as u64);
    let mut data = Vec::new();
    query(&root, &[], &mut data).unwrap();
    let lines: Vec<Value> = data
        .split(|b| *b == b'\n')
        .filter(|s| !s.is_empty())
        .map(|s| serde_json::from_slice(s).unwrap())
        .collect();
    assert!(lines[0]["at"].as_u64().unwrap() > 100);
    assert_eq!(lines.last().unwrap()["at"], 199);
    data.clear();
    query(&root, &["since", "198"], &mut data).unwrap();
    assert_eq!(data.iter().filter(|b| **b == b'\n').count(), 2);
    data.clear();
    query(&root, &["fault-3-198"], &mut data).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&data).unwrap()["at"], 198);
    assert!(query(&root, &["since", "bad"], &mut data).is_err());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn first_snapshot_survives_failed_followup_and_shares_the_history_id() {
    // Isolate PATH in a child so the real capture thread cannot send a network request.
    const CHILD: &str = "WRT_CAPTURE_TEST_ROOT";
    let Some(root) = std::env::var_os(CHILD) else {
        let root = std::env::temp_dir().join(format!("wrt-exit-{}", std::process::id()));
        std::fs::create_dir_all(root.join("var/run")).unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "core::wecom::capture::tests::first_snapshot_survives_failed_followup_and_shares_the_history_id"])
            .env("PATH", &root)
            .env(CHILD, &root)
            .output().unwrap();
        let entries = read(&root).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        let rows: Vec<Value> = serde_json::Deserializer::from_slice(&entries)
            .into_iter()
            .map(Result::unwrap)
            .collect();
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|row| row["id"] == "fault-3-200"));
        assert_eq!(rows[0]["phase"], "first");
        assert_eq!(rows[0]["proxy"]["status"], 503);
        assert_eq!(rows[0]["direct"]["status"], 200);
        assert_eq!(rows[1]["phase"], "followup");
        assert_eq!(rows[1]["checks"]["gstatic"]["phase"], "unknown");
        assert_eq!(rows[2]["phase"], "confirmed");
        assert_eq!(rows[2]["followup"], false);
        return;
    };
    let root = Path::new(&root);
    let mut recorder = Recorder::default();
    for phase in ["first", "confirmed"] {
        let mut trace = Trace::new(root, Check::new(Ok(503), 21), phase == "first", None);
        trace.direct = Some(Check::new(Ok(200), 42));
        recorder.record(root, trace, 200, phase);
        recorder.job.take().unwrap().join().unwrap();
    }
}

#[test]
fn original_http_error_and_timeout_do_not_leak_diagnostics() {
    let error = std::io::Error::new(std::io::ErrorKind::TimedOut, "private.example.test/token");
    let timeout = Check::new(Err(error), 4000);
    assert_eq!(timeout.passed(true), Some(false));
    assert_eq!(timeout.value()["error"], "timeout");
    assert!(!timeout.value().to_string().contains("private"));
    let http = Check::new(Ok(503), 35);
    assert_eq!(http.value()["status"], 503);
    assert_eq!(http.passed(true), Some(false));
    assert_eq!(Check::new(Ok(200), 1).passed(true), Some(false));
    assert_eq!(Check::new(Ok(302), 1).passed(false), Some(true));
    assert_eq!(
        Check::new(Err(std::io::ErrorKind::NotFound.into()), 0).passed(true),
        None
    );
}
