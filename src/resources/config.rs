//! Declared costs are reservations per execution. One merged invocation
//! takes the largest of its requests rather than charging per ticket.

use crate::config::{Kind, Rules};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Gpu {
    #[default]
    None,
    Shared,
    Exclusive,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Disk {
    #[default]
    Normal,
    Heavy,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Budget {
    /// Record sampled peaks of active process groups, off by default.
    pub measure: bool,
    /// Learn CPU and RSS reservations from sampled commands. Enables measurement.
    pub learn: bool,
    pub cpu: Option<usize>,
    #[serde(deserialize_with = "bytes")]
    pub memory: u64,
    pub reserve_cpu: usize,
    #[serde(deserialize_with = "bytes")]
    pub reserve_memory: u64,
    /// Projects using the same directory share live reservations.
    pub coordinator: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Request {
    #[serde(default = "one")]
    pub cpu: usize,
    #[serde(deserialize_with = "bytes")]
    pub memory: u64,
    pub gpu: Gpu,
    pub disk: Disk,
}

fn one() -> usize {
    1
}

impl Request {
    pub(crate) fn from_kind(k: &Kind) -> Self {
        k.resources.unwrap_or(Self { cpu: k.jobs.unwrap_or(1).max(1) as usize, ..Self::default() })
    }

    pub(crate) fn merge(self, other: Self) -> Self {
        Self {
            cpu: self.cpu.max(other.cpu),
            memory: self.memory.max(other.memory),
            gpu: self.gpu.max(other.gpu),
            disk: self.disk.max(other.disk),
        }
    }

    pub(super) fn add(self, other: Self) -> Self {
        Self {
            cpu: self.cpu.saturating_add(other.cpu),
            memory: self.memory.saturating_add(other.memory),
            ..self.merge(other)
        }
    }
}

pub fn validate(rules: &Rules) -> Result<(), String> {
    if let Some(b) = &rules.resources {
        if b.coordinator.as_ref().is_some_and(|p| !p.is_absolute()) {
            return Err("resources.coordinator must be an absolute directory".into());
        }
        if b.cpu.is_some_and(|n| n <= b.reserve_cpu) {
            return Err("resources.cpu must exceed resources.reserve_cpu".into());
        }
        if b.memory != 0 && b.memory <= b.reserve_memory {
            return Err("resources.memory must exceed resources.reserve_memory".into());
        }
    }
    for (name, k) in &rules.kinds {
        if k.resources.is_some_and(|r| r.cpu == 0) {
            return Err(format!("kinds.{name}.resources.cpu must be positive"));
        }
    }
    if rules.owner.yield_on_interactive && (rules.outside.programs.is_empty() || rules.outside.owner_flags.is_empty()) {
        return Err("owner.yield_on_interactive requires outside.programs and outside.owner_flags".into());
    }
    Ok(())
}

fn bytes<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Size {
        Bytes(u64),
        Text(String),
    }
    let text = match Size::deserialize(d)? {
        Size::Bytes(n) => return Ok(n),
        Size::Text(s) => s,
    };
    let invalid = || serde::de::Error::custom("expected bytes or an integer with B, KiB, MiB, GiB or TiB");
    let number = text.trim();
    let i = number.find(|c: char| !c.is_ascii_digit()).unwrap_or(number.len());
    let multiplier = match number[i..].trim() {
        "B" | "" => 1,
        "KiB" => 1 << 10,
        "MiB" => 1 << 20,
        "GiB" => 1 << 30,
        "TiB" => 1 << 40,
        _ => return Err(invalid()),
    };
    number[..i].parse::<u64>().ok().and_then(|n| n.checked_mul(multiplier)).ok_or_else(invalid)
}
