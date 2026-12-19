//! Where in the config a fault lies, so every config error names the file,
//! the line and the key: `agentq.toml:12: kinds.test.lane: no lane "gpu"`.
//! TOML's own errors carry a byte offset, found as the key holding it; the
//! queue's checks name a key path, found as the line that sets it.

use toml::de::{DeTable, DeValue};

/// A TOML error as `{origin}:{line}: {key}: {message}`, then the line itself.
pub fn toml_error(origin: &str, text: &str, e: &toml::de::Error) -> String {
    let Some(span) = e.span() else { return format!("{origin}: {}", e.message()) };
    let key = key_at(text, span.start).map_or(String::new(), |k| format!("{k}: "));
    let line = line_at(text, span.start);
    format!("{origin}:{line}: {key}{}{}", e.message().trim_end(), quote(text, line))
}

/// A check's fault (`kinds.test: no lane "gpu"`) as `{origin}:{line}: {fault}`,
/// the line the one setting its leading key path, as deep as the file names it.
pub fn check_error(origin: &str, text: &str, fault: &str) -> String {
    let path = fault.split([':', ' ']).next().unwrap_or("");
    match line_of(text, path) {
        Some(line) => format!("{origin}:{line}: {fault}{}", quote(text, line)),
        None => format!("{origin}: {fault}"),
    }
}

/// `\n  12 | lane = "gpu"`: the line (1-based) as written.
fn quote(text: &str, line: usize) -> String {
    text.lines().nth(line - 1).map_or(String::new(), |l| format!("\n  {line} | {}", l.trim_end()))
}

fn line_at(text: &str, at: usize) -> usize {
    text[..at.min(text.len())].matches('\n').count() + 1
}

/// The dotted key path of the last key written at or before byte `at`:
/// the key itself, or the key whose value holds it.
fn key_at(text: &str, at: usize) -> Option<String> {
    let doc = DeTable::parse(text).ok()?;
    let mut keys = Vec::new();
    every_key(doc.get_ref(), &mut Vec::new(), &mut keys);
    keys.into_iter().filter(|(start, _)| *start <= at).max_by_key(|(start, _)| *start).map(|(_, path)| path)
}

/// Each key in the table and the tables under it: where it is written, and its path.
fn every_key(table: &DeTable, above: &mut Vec<String>, out: &mut Vec<(usize, String)>) {
    for (k, v) in table.iter() {
        above.push(k.get_ref().to_string());
        out.push((k.span().start, above.join(".")));
        if let DeValue::Table(t) = v.get_ref() {
            every_key(t, above, out);
        }
        above.pop();
    }
}

/// The line (1-based) setting `dotted`, or its deepest part the file names.
fn line_of(text: &str, dotted: &str) -> Option<usize> {
    let doc = DeTable::parse(text).ok()?;
    let mut table = doc.get_ref();
    let mut found = None;
    for part in dotted.split('.').filter(|p| !p.is_empty()) {
        let Some((k, v)) = table.iter().find(|(k, _)| k.get_ref() == part) else { break };
        found = Some(line_at(text, k.span().start));
        match v.get_ref() {
            DeValue::Table(t) => table = t,
            _ => break,
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str =
        "[runner]\npoll_ms = 500\n\n[kinds.test]\nmode = \"script\"\ncommand = [\"x\"]\nlane = \"gpu\"\n";

    #[test]
    fn a_key_path_is_found_at_the_line_setting_it() {
        assert_eq!(line_of(TEXT, "kinds.test.lane"), Some(7));
        assert_eq!(line_of(TEXT, "runner.poll_ms"), Some(2));
        assert_eq!(line_of(TEXT, "kinds.test.limits"), Some(4), "the deepest part the file names");
        assert_eq!(line_of(TEXT, "hold.lanes"), None);
    }

    #[test]
    fn an_offset_is_found_as_the_key_holding_it() {
        let at = TEXT.find("\"gpu\"").unwrap();
        assert_eq!(key_at(TEXT, at).as_deref(), Some("kinds.test.lane"));
        let at = TEXT.find("poll_ms").unwrap();
        assert_eq!(key_at(TEXT, at).as_deref(), Some("runner.poll_ms"));
    }

    #[test]
    fn a_check_names_the_file_the_line_and_quotes_it() {
        let s = check_error("/p/agentq.toml", TEXT, "kinds.test: no lane \"gpu\" (lanes: main)");
        assert_eq!(s, "/p/agentq.toml:4: kinds.test: no lane \"gpu\" (lanes: main)\n  4 | [kinds.test]");
    }
}
