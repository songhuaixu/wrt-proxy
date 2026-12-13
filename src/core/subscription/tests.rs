use super::*;
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "wrt-proxy-subscription-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn file(&self, name: &str, contents: &Value) -> OsString {
        let path = self.0.join(name);
        fs::write(&path, serde_json::to_vec(contents).unwrap()).unwrap();
        path.into_os_string()
    }

    fn config(&self) -> OsString {
        self.file(
            "config.json",
            &json!({
                "secret": "private-control-token",
                "proxy-providers": {
                    "primary": {
                        "type": "http", "path": "./providers/primary.yaml",
                        "url": "https://previous.example/?token=private-old-token",
                        "filter": "current", "exclude-filter": "skip", "exclude-type": "http",
                        "header": {"user-AGENT": ["Current agent"], "Accept": ["application/yaml"]}
                    },
                    "secondary": {"type": "file", "path": "custom.yaml"}
                },
                "rules": ["MATCH,PROXY"]
            }),
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn execute_text(args: &[OsString], input: &str) -> Result<String, String> {
    let mut output = Vec::new();
    execute(args, input.as_bytes(), &mut output)?;
    Ok(String::from_utf8(output).unwrap())
}

fn render(config: &OsString, filters: &OsString, agent: &str, url: &str) -> Result<Value, String> {
    let result = execute_text(
        &[
            "subscription-render".into(),
            config.clone(),
            filters.clone(),
            agent.into(),
        ],
        url,
    )?;
    Ok(serde_json::from_str(&result).unwrap())
}

#[test]
fn validates_the_primary_provider_http_rules() {
    let fixture = Fixture::new();
    assert_eq!(
        execute_text(&["subscription-check".into(), fixture.config()], ""),
        Ok(String::new())
    );
    let relative = fixture.file(
        "relative.json",
        &json!({"proxy-providers":{"primary":{"path":"providers/primary.yaml","type":"http"}}}),
    );
    assert!(execute_text(&["subscription-check".into(), relative], "").is_ok());
    for provider in [
        json!({"type":"file","path":"./providers/primary.yaml"}),
        json!({"type":"http","path":"/tmp/user-file.yaml"}),
        json!("private-control-token"),
    ] {
        let config = fixture.file("bad.json", &json!({"proxy-providers":{"primary":provider}}));
        let error = execute_text(&["subscription-check".into(), config], "").unwrap_err();
        assert!(!error.contains("private-control-token"));
    }
}

#[test]
fn replacing_the_current_url_preserves_other_settings_and_canonicalizes_user_agent() {
    let fixture = Fixture::new();
    let url = "HtTPS://user:secret@[2001:db8::7]:8443/a?token=secret#frag";
    let result = render(&fixture.config(), &"".into(), "Replacement 1.2", url).unwrap();
    let primary = &result["proxy-providers"]["primary"];
    assert_eq!(primary["url"], url);
    assert_eq!(primary["filter"], "current");
    assert_eq!(primary["exclude-filter"], "skip");
    assert_eq!(
        primary["header"],
        json!({"User-Agent":["Replacement 1.2"],"Accept":["application/yaml"]})
    );
    assert_eq!(
        result["proxy-providers"]["secondary"]["path"],
        "custom.yaml"
    );
    assert_eq!(result["rules"], json!(["MATCH,PROXY"]));
    assert_eq!(result["secret"], "private-control-token");
}

#[test]
fn switching_subscriptions_replaces_old_filters_and_profile_user_agent() {
    let fixture = Fixture::new();
    let config = fixture.config();
    let filters = fixture.file(
        "saved.json",
        &json!({"filter":"Selected", "exclude-type":false, "user-agent":["Profile 2", "Fallback"]}),
    );
    let url = "https://next.example/a?token=xyz";
    let result = render(&config, &filters, "", url).unwrap();
    let primary = result["proxy-providers"]["primary"].as_object().unwrap();
    assert_eq!(primary["filter"], "Selected");
    assert!(!primary.contains_key("exclude-filter"));
    assert!(!primary.contains_key("exclude-type"));
    assert_eq!(
        primary["header"]["User-Agent"],
        json!(["Profile 2", "Fallback"])
    );

    let missing = fixture.0.join("missing").into_os_string();
    let result = render(&config, &missing, "", url).unwrap();
    let primary = result["proxy-providers"]["primary"].as_object().unwrap();
    assert!(!primary.contains_key("filter"));
    assert_eq!(primary["header"], json!({"Accept":["application/yaml"]}));
    let bad = fixture.file("invalid.json", &json!(["private-filter"]));
    assert!(
        !render(&config, &bad, "", url)
            .unwrap_err()
            .contains("private-filter")
    );

    let old_without_other_headers = fixture.file(
        "one-header.json",
        &json!({"proxy-providers":{"primary":{
            "type":"http", "path":"./providers/primary.yaml", "header":{"User-Agent":["Old"]}
        }}}),
    );
    let result = render(&old_without_other_headers, &missing, "", url).unwrap();
    assert!(
        !result["proxy-providers"]["primary"]
            .as_object()
            .unwrap()
            .contains_key("header")
    );
}

#[test]
fn refuses_invalid_or_overlong_urls_without_printing_them() {
    let fixture = Fixture::new();
    let config = fixture.config();
    for url in [
        "",
        "ftp://no.example/a",
        "https:///missing",
        "https://@missing.example",
        "https://host.example:abc/",
        "https://host.example/space here",
        "https://a@b@c/secret",
        "https://[broken]/private",
        "https://example.org/\nsecret",
        "https://example.org/\0secret",
    ] {
        assert!(render(&config, &"".into(), "", url).is_err(), "{url:?}");
    }
    let prefix = "https://example.com/";
    let max = format!("{prefix}{}", "x".repeat(4096 - prefix.len()));
    assert!(render(&config, &"".into(), "", &max).is_ok());
    assert!(render(&config, &"".into(), "", &(max + "x")).is_err());
    assert!(render(&config, &"".into(), "\nshould fail", "https://example.org").is_err());
}

#[test]
fn captures_only_user_agent_and_filters_for_the_saved_profile() {
    let fixture = Fixture::new();
    let result = execute_text(&["subscription-filters".into(), fixture.config()], "").unwrap();
    let filters: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(
        filters,
        json!({
            "filter":"current", "exclude-filter":"skip", "exclude-type":"http", "user-agent":["Current agent"]
        })
    );
}

#[test]
fn subscription_plans_distinguish_offline_set_cache_reuse_and_explicit_refresh() {
    for (input, expected) in [
        (["set", "0", "0", "0"], "rewrite pending 0 0 0 keep 0\n"),
        (["set", "1", "0", "0"], "rewrite ready 0 1 0 keep 1\n"),
        (["use", "0", "0", "0"], "rewrite ready 0 0 0 clear 0\n"),
        (["use", "0", "0", "1"], "rewrite ready 0 0 0 reuse 0\n"),
        (["use", "1", "0", "0"], "rewrite ready 1 1 1 clear 1\n"),
        (["use", "1", "0", "1"], "rewrite ready 1 1 1 reuse 0\n"),
        (["update", "1", "0", "0"], "refresh ready 0 0 0 keep 1\n"),
        (["update", "1", "1", "0"], "rewrite ready 0 1 0 keep 1\n"),
    ] {
        let args: Vec<OsString> = std::iter::once("subscription-plan")
            .chain(input)
            .map(OsString::from)
            .collect();
        assert_eq!(execute_text(&args, ""), Ok(expected.into()), "{input:?}");
    }
    for input in [
        ["update", "0", "0", "0"],
        ["no-mode", "0", "0", "0"],
        ["set", "true", "0", "0"],
    ] {
        let args: Vec<OsString> = std::iter::once("subscription-plan")
            .chain(input)
            .map(OsString::from)
            .collect();
        assert!(execute_text(&args, "").is_err(), "{input:?}");
    }
    assert!(execute_text(&["subscription-plan".into(), "set".into()], "").is_err());
}
