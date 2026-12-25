//! The variables that carry a key of the telemetry receiver. The loop needs them to send; a program
//! it starts does not.

use std::process::Command;

/// The variables that carry a key for one kind of data (`"LOGS_"`, `"METRICS_"`, `"TRACES_"`), or
/// for all kinds (`""`).
pub fn key_variables_of(kind: &str) -> [String; 3] {
    ["HEADERS", "CLIENT_KEY", "CLIENT_CERTIFICATE"].map(|what| format!("OTEL_EXPORTER_OTLP_{kind}{what}"))
}

/// Every variable that carries a key.
pub fn key_variables() -> impl Iterator<Item = String> {
    ["", "LOGS_", "METRICS_", "TRACES_"]
        .into_iter()
        .flat_map(key_variables_of)
}

/// `command` without the variables that carry a key, whatever this process has set.
pub fn withhold_keys(command: &mut Command) -> &mut Command {
    for name in key_variables() {
        command.env_remove(name);
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_of_data_and_the_general_variables_are_covered() {
        let mut expected = Vec::new();
        for kind in ["", "LOGS_", "METRICS_", "TRACES_"] {
            for what in ["HEADERS", "CLIENT_KEY", "CLIENT_CERTIFICATE"] {
                expected.push(format!("OTEL_EXPORTER_OTLP_{kind}{what}"));
            }
        }
        assert_eq!(key_variables().collect::<Vec<_>>(), expected);
    }

    #[test]
    fn a_command_is_told_to_drop_the_keys_and_nothing_else() {
        let mut command = Command::new("program");
        command.env("OTEL_EXPORTER_OTLP_ENDPOINT", "http://receiver.invalid");
        withhold_keys(&mut command);
        let set: Vec<_> = command.get_envs().filter(|(_, v)| v.is_some()).collect();
        let dropped = command.get_envs().filter(|(_, v)| v.is_none()).count();
        assert_eq!(set.len(), 1);
        assert_eq!(dropped, key_variables().count());
    }
}
