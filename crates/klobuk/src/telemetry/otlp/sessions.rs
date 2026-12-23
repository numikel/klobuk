//! Claude Code's own metrics and events, for the worker and reviewer sessions (`[telemetry] workers`).
//!
//! An agent can read the environment of its session, so no key of the receiver goes there: the
//! variables that hold one are overridden with nothing, and an address that carries one is not passed
//! on. The sessions send to what the `OTEL_EXPORTER_OTLP_*` variables of the loop name, in practice a
//! Collector that adds the key itself.

use std::net::IpAddr;

use super::{address, host, records, Address};

/// What a session is, as its resource attributes say it.
pub struct Session<'a> {
    /// The issue the work is for: of a reviewer, the reviewed one.
    pub issue: &'a str,
    pub run: &'a str,
    pub attempt: i64,
    pub role: &'a str,
    pub root: &'a std::path::Path,
}

/// The kinds Claude Code sends: its events are OTLP logs. Traces are a beta there and stay off.
const SIGNALS: [&str; 2] = ["METRICS", "LOGS"];

/// The variables that carry a key of the receiver, as `OTEL_EXPORTER_OTLP_[<kind>_]<what>`.
const KEYS: [&str; 3] = ["HEADERS", "CLIENT_KEY", "CLIENT_CERTIFICATE"];

/// Everything that would put text of a session into what it sends.
const CONTENT: [&str; 8] = [
    "OTEL_LOG_USER_PROMPTS",
    "OTEL_LOG_ASSISTANT_RESPONSES",
    "OTEL_LOG_TOOL_DETAILS",
    "OTEL_LOG_TOOL_CONTENT",
    "OTEL_LOG_RAW_API_BODIES",
    "ENABLE_BETA_TRACING_DETAILED",
    "CLAUDE_CODE_ENHANCED_TELEMETRY_BETA",
    "ENABLE_ENHANCED_TELEMETRY_BETA",
];

type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

/// Whether an address may carry a key. The path of another computer can be a token, so only the
/// paths of the protocol are taken from there; a Collector on this computer may have any.
fn may_hold_key(a: &Address) -> bool {
    let url = &a.url;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return true;
    }
    let host = url.host_str().unwrap_or_default();
    let ip = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>();
    let here = host == "localhost" || ip.is_ok_and(|ip| ip.is_loopback());
    !here && !matches!(url.path().trim_end_matches('/'), "" | "/v1/metrics" | "/v1/logs")
}

/// Where a session sends one kind, `None` when nowhere.
fn endpoint(env: Env<'_>, signal: &str) -> Option<String> {
    let a = address(env, signal).ok().flatten().filter(|a| !may_hold_key(a))?;
    let url = a.url.as_str();
    Some(if a.own {
        url.to_string()
    } else {
        format!("{}/v1/{}", url.trim_end_matches('/'), signal.to_lowercase())
    })
}

/// The variables a session is started with, over whatever it would inherit.
pub fn environment(env: Env<'_>, session: &Session<'_>) -> Vec<(String, String)> {
    let mut vars: Vec<(String, String)> = Vec::new();
    let mut set = |name: String, value: &str| vars.push((name, value.to_string()));
    set("CLAUDE_CODE_ENABLE_TELEMETRY".into(), "1");
    for signal in ["", "METRICS_", "LOGS_", "TRACES_"] {
        for what in KEYS {
            set(format!("OTEL_EXPORTER_OTLP_{signal}{what}"), "");
        }
    }
    // an inherited address can hold a key too: every one of them is set
    set("OTEL_EXPORTER_OTLP_ENDPOINT".into(), "");
    set("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT".into(), "");
    set("OTEL_TRACES_EXPORTER".into(), "none");
    for signal in SIGNALS {
        let to = endpoint(env, signal);
        set(
            format!("OTEL_{signal}_EXPORTER"),
            if to.is_some() { "otlp" } else { "none" },
        );
        let protocol = env(&format!("OTEL_EXPORTER_OTLP_{signal}_PROTOCOL"))
            .or_else(|| env("OTEL_EXPORTER_OTLP_PROTOCOL"));
        let json = protocol.is_some_and(|p| p.trim().eq_ignore_ascii_case("http/json"));
        set(
            format!("OTEL_EXPORTER_OTLP_{signal}_PROTOCOL"),
            if json { "http/json" } else { "http/protobuf" },
        );
        set(
            format!("OTEL_EXPORTER_OTLP_{signal}_ENDPOINT"),
            to.as_deref().unwrap_or_default(),
        );
    }
    for name in CONTENT {
        set(name.into(), "0");
    }
    set("OTEL_RESOURCE_ATTRIBUTES".into(), &attributes(env, session));
    vars
}

/// What the loop's own variable holds, then what joins the session with the data of klobuk.
fn attributes(env: Env<'_>, s: &Session<'_>) -> String {
    let own = [
        ("klobuk.issue", s.issue.to_string()),
        ("klobuk.run", s.run.to_string()),
        ("klobuk.run.attempt", s.attempt.to_string()),
        ("klobuk.role", s.role.to_string()),
        ("vcs.repository.name", records::repository(s.root)),
    ];
    env("OTEL_RESOURCE_ATTRIBUTES")
        .into_iter()
        .map(|v| v.trim().trim_end_matches(',').to_string())
        .chain(own.iter().map(|(k, v)| format!("{k}={}", encode(v))))
        .collect::<Vec<_>>()
        .join(",")
}

/// Percent encoding: the variable takes no space, comma, semicolon, quote or non-ASCII character.
fn encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => char::from(b).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// What `klobuk repo doctor` says of the sessions: whether all is well, and each thing to know. Only
/// the host of an address is shown.
pub fn check(env: Env<'_>) -> (bool, Vec<String>) {
    let mut ok = true;
    let mut said = Vec::new();
    let mut sent = Vec::new();
    for signal in SIGNALS {
        let kind = signal.to_lowercase();
        let Ok(Some(a)) = address(env, signal) else {
            // a broken address is named among the problems of the loop
            continue;
        };
        let advice = format!(
            "point OTEL_EXPORTER_OTLP_{signal}_ENDPOINT at a Collector on this computer that adds the key"
        );
        if may_hold_key(&a) {
            ok = false;
            said.push(format!(
                "sessions send no {kind}: the address may hold a key (user, password, query, fragment, or a path \
                 on another computer); {advice}"
            ));
            continue;
        }
        let host = host(&a.url);
        let keyed = KEYS.iter().any(|what| {
            env(&format!("OTEL_EXPORTER_OTLP_{signal}_{what}")).is_some()
                || env(&format!("OTEL_EXPORTER_OTLP_{what}")).is_some()
        });
        if keyed {
            ok = false;
            said.push(format!(
                "sessions send {kind} to {host} without the key it needs: {advice}, and unset the header \
                 and client key variables that cover {kind}"
            ));
        } else {
            sent.push(format!("{kind} to {host}"));
        }
    }
    if !sent.is_empty() {
        said.insert(0, format!("sessions send {}", sent.join(" and ")));
    }
    if said.is_empty() {
        ok = false;
        said.push("sessions send nothing: no usable address for logs or metrics".to_string());
    }
    (ok, said)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn lookup(vars: &'static [(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        move |name| vars.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string())
    }

    fn started(vars: &'static [(&str, &str)]) -> BTreeMap<String, String> {
        let session = Session {
            issue: "kb-1",
            run: "r1",
            attempt: 2,
            role: "worker",
            root: std::path::Path::new("/x/my project, zażółć"),
        };
        environment(&lookup(vars), &session).into_iter().collect()
    }

    #[test]
    fn a_kind_keeps_its_own_address_and_the_general_one_gets_its_path() {
        let env = started(&[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:4318/base"),
            ("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT", "http://localhost:1/logs-here"),
            ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json"),
        ]);
        assert_eq!(
            env["OTEL_EXPORTER_OTLP_METRICS_ENDPOINT"],
            "http://127.0.0.1:4318/base/v1/metrics"
        );
        assert_eq!(
            env["OTEL_EXPORTER_OTLP_LOGS_ENDPOINT"],
            "http://localhost:1/logs-here"
        );
        assert_eq!(env["OTEL_EXPORTER_OTLP_LOGS_PROTOCOL"], "http/json");
        assert_eq!(env["OTEL_EXPORTER_OTLP_ENDPOINT"], "");
    }

    #[test]
    fn a_kind_without_a_usable_address_is_off() {
        for vars in [
            &[][..],
            &[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://user:sekret@a:4318")],
            &[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://a:4318?token=sekret")],
            &[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://a:4318#sekret")],
            &[("OTEL_EXPORTER_OTLP_ENDPOINT", "https://a/ingest/sekret")],
            &[(
                "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
                "https://a/sekret/v1/metrics",
            )],
            &[
                ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://a:4318"),
                ("OTEL_SDK_DISABLED", "true"),
            ],
            &[
                ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://a:4317"),
                ("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc"),
            ],
        ] {
            let env = started(vars);
            assert_eq!(env["OTEL_METRICS_EXPORTER"], "none");
            assert_eq!(env["OTEL_LOGS_EXPORTER"], "none");
            assert_eq!(env["OTEL_EXPORTER_OTLP_METRICS_ENDPOINT"], "");
            assert!(!env.values().any(|v| v.contains("sekret")));
        }
    }

    #[test]
    fn an_attribute_value_is_encoded() {
        let env = started(&[]);
        assert!(env["OTEL_RESOURCE_ATTRIBUTES"]
            .ends_with("vcs.repository.name=my%20project%2C%20za%C5%BC%C3%B3%C5%82%C4%87"));
    }

    #[test]
    fn doctor_warns_about_a_key_and_names_only_the_host() {
        let said = |vars| {
            let (ok, lines) = check(&lookup(vars));
            (ok, lines.join("; "))
        };
        let (ok, line) = said(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://a:4318")]);
        assert_eq!(
            (ok, line.as_str()),
            (true, "sessions send metrics to a:4318 and logs to a:4318")
        );
        // the headers of the traces are no concern of the sessions
        let (ok, _) = said(&[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://a:4318"),
            ("OTEL_EXPORTER_OTLP_TRACES_HEADERS", "k=sekret"),
        ]);
        assert!(ok);
        for vars in [
            &[
                ("OTEL_EXPORTER_OTLP_ENDPOINT", "https://a"),
                ("OTEL_EXPORTER_OTLP_HEADERS", "k=sekret"),
            ][..],
            &[("OTEL_EXPORTER_OTLP_ENDPOINT", "https://u:sekret@a")],
        ] {
            let (ok, line) = said(vars);
            assert!(!ok);
            assert!(line.contains("Collector") && !line.contains("sekret") && !line.contains("otlp:"));
        }
        assert!(!said(&[]).0);
    }
}
