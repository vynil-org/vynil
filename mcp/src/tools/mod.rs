pub mod delete_instance;
pub mod force_package_scan;
pub mod get_instance_status;
pub mod get_package_info;
pub mod list_instances;
pub mod list_packages;
pub mod upsert_instance;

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
    fn leaves_plain_text_untouched() {
        assert_eq!(strip_ansi("plain line"), "plain line");
    }
}
