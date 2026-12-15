//! A cargo request read apart: its packages, its shape (every other flag)
//! and the test binaries' arguments after `--`. Two requests merge into one
//! cargo invocation only when their shapes are the same and the shape is
//! made of flags that mean the same for every package selected.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CargoRequest {
    pub packages: Vec<String>,
    /// Every flag but the packages, in order (target selection, profile).
    pub shape: Vec<String>,
    /// After `--`: the test binaries' filter and flags.
    pub after: Vec<String>,
    /// Can share an invocation with requests of the same shape.
    pub mergeable: bool,
    /// Why not, when not.
    pub alone_because: Option<String>,
}

/// Flags that select the same thing in every package, alone.
/// (`--doc` is not here: doctests cannot be built apart with `--no-run`.)
const PLAIN: [&str; 8] =
    ["--lib", "--bins", "--tests", "--benches", "--examples", "--all-targets", "--release", "--no-fail-fast"];
/// Flags that take a name and select the same thing in every package.
const NAMED: [&str; 4] = ["--test", "--bin", "--example", "--bench"];

pub fn parse(args: &[String]) -> CargoRequest {
    let (before, after) = match args.iter().position(|a| a == "--") {
        Some(i) => (&args[..i], args[i + 1..].to_vec()),
        None => (args, Vec::new()),
    };
    let mut packages = Vec::new();
    let mut shape = Vec::new();
    let mut alone: Option<String> = None;
    let mut it = before.iter();
    while let Some(a) = it.next() {
        if a == "-p" || a == "--package" {
            match it.next() {
                Some(p) => packages.push(p.clone()),
                None => alone = Some(format!("{a} with no package")),
            }
            continue;
        }
        if let Some(p) = a.strip_prefix("--package=").or_else(|| a.strip_prefix("-p").filter(|p| !p.is_empty())) {
            packages.push(p.to_string());
            continue;
        }
        if PLAIN.contains(&a.as_str()) {
            shape.push(a.clone());
            continue;
        }
        if NAMED.contains(&a.as_str()) {
            shape.push(a.clone());
            match it.next() {
                Some(n) => shape.push(n.clone()),
                None => alone = Some(format!("{a} with no name")),
            }
            continue;
        }
        shape.push(a.clone());
        alone.get_or_insert_with(|| format!("{a} is not a flag the queue merges"));
    }
    if packages.is_empty() {
        alone.get_or_insert_with(|| "no -p: the queue merges only requests naming their packages".into());
    }
    CargoRequest { packages, shape, after, mergeable: alone.is_none(), alone_because: alone }
}

impl CargoRequest {
    /// The key requests merge by.
    pub fn shape_key(&self) -> String {
        self.shape.join(" ")
    }

    pub fn release(&self) -> bool {
        self.shape.iter().any(|s| s == "--release")
    }

    /// Selects no target: doctests run as `cargo test` would run them.
    pub fn all_targets(&self) -> bool {
        !self.shape.iter().any(|s| NAMED.contains(&s.as_str()) || PLAIN[..6].contains(&s.as_str()))
    }

    /// The packages joined, the key a timing is kept under.
    pub fn key(&self) -> String {
        let mut p = self.packages.clone();
        p.sort();
        p.join(",")
    }
}
