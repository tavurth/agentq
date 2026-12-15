//! What freshness a binary job asks of the binary it runs on.

use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Needs {
    /// The binary holds the current Rust sources of every crate it is built from.
    Built,
    /// Any built binary: the change was to data read at run time.
    Any,
    /// Only these crates' current sources must be in it.
    Crates(Vec<String>),
    /// The binary built from exactly this source state (`agentq fingerprint`).
    Fingerprint(String),
}

impl Needs {
    pub fn parse(s: &str) -> Result<Needs, String> {
        let bad = || format!("--needs {s:?}: want built, any, crates=A,B or fingerprint=HASH");
        match s.split_once('=') {
            None if s == "built" => Ok(Needs::Built),
            None if s == "any" => Ok(Needs::Any),
            Some(("crates", list)) => {
                let crates: Vec<String> =
                    list.split(',').map(str::trim).filter(|c| !c.is_empty()).map(String::from).collect();
                if crates.is_empty() {
                    return Err(bad());
                }
                Ok(Needs::Crates(crates))
            }
            Some(("fingerprint", h)) if !h.trim().is_empty() => Ok(Needs::Fingerprint(h.trim().into())),
            _ => Err(bad()),
        }
    }
}

impl fmt::Display for Needs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Needs::Built => write!(f, "built"),
            Needs::Any => write!(f, "any"),
            Needs::Crates(c) => write!(f, "crates={}", c.join(",")),
            Needs::Fingerprint(h) => write!(f, "fingerprint={h}"),
        }
    }
}
