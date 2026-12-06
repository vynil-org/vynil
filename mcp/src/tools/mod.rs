pub mod delete_instance;
pub mod force_package_scan;
pub mod get_instance_status;
pub mod get_package_info;
pub mod list_instances;
pub mod list_packages;
pub mod upsert_instance;

use crate::vynil::diag::DiagError;

/// User-facing tool error for a failed diagnostic API call, distinguishing a denied identity
/// (`VMP-103`), an unavailable or disabled diagnostic server (`VMP-102`) and any other cluster failure
/// (`VMP-101`). `action` completes "while …".
pub(crate) fn diag_failure_message(action: &str, e: &DiagError) -> String {
    match e {
        DiagError::Forbidden(_) => format!(
            "VMP-103: The diagnostic API denied the MCP identity while {action}: {e}\n\
             The MCP ServiceAccount needs `get` on the vynil.solidite.fr instances and on the \
             admin.vynil.solidite.fr resources."
        ),
        DiagError::Disabled(_) | DiagError::Unavailable(_) => format!(
            "VMP-102: The diagnostic API is not available while {action}: {e}\n\
             Check that vynil-server is deployed with its APIService, and that the item is enabled."
        ),
        _ => format!(
            "VMP-101: Failed while {action}: {e}\n\
             Check that the MCP server has access to the Kubernetes API and try again."
        ),
    }
}

/// The lines of a log blob served by the diagnostic API.
pub(crate) fn log_lines(text: &str) -> Vec<String> {
    text.lines().map(str::to_string).collect()
}

/// Format the tail (last 30 lines) of a job's logs for inclusion in an error
/// message, indented and stripped of ANSI escapes for readability. Shared by the
/// install/teardown/scan failure paths.
pub(crate) fn format_job_logs(logs: &[String]) -> String {
    if logs.is_empty() {
        return "(no logs available from the job)".to_string();
    }
    logs.iter()
        .rev()
        .take(30)
        .rev()
        .map(|l| format!("  {}", strip_ansi(l)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Remove ANSI/VT100 CSI escape sequences (e.g. `\x1b[33m`) so log lines render
/// cleanly for an LLM consumer.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next(); // consume '['
                // Consume parameter/intermediate bytes until the final byte (a letter).
                while let Some(&nc) = chars.peek() {
                    chars.next();
                    if nc.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_csi_color_codes() {
        let input = "\x1b[2m2026\x1b[0m \x1b[33mWARN\x1b[0m message";
        assert_eq!(strip_ansi(input), "2026 WARN message");
    }

    #[test]
    fn diag_failures_get_distinct_codes() {
        let forbidden = diag_failure_message("x", &DiagError::Forbidden("no".into()));
        assert!(forbidden.starts_with("VMP-103"), "{forbidden}");
        assert!(forbidden.contains("`get`"), "{forbidden}");
        for e in [
            DiagError::Disabled("d".into()),
            DiagError::Unavailable("u".into()),
        ] {
            assert!(diag_failure_message("x", &e).starts_with("VMP-102"));
        }
        let other = diag_failure_message("reading", &DiagError::Other("boom".into()));
        assert!(other.starts_with("VMP-101") && other.contains("reading") && other.contains("boom"));
    }

    #[test]
    fn leaves_plain_text_untouched() {
        assert_eq!(strip_ansi("plain line"), "plain line");
    }
}
