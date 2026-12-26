// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Strict reader for native Verilator counters. The full key, including
//! instance and source location, identifies a point, never its line alone.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::Write;

const HEADER: &str = "# SystemC::Coverage-3";

pub struct Database(BTreeMap<String, u64>);

#[derive(Default, Debug, Serialize, Deserialize, PartialEq)]
pub struct Counts {
    pub covered: usize,
    pub total: usize,
}

fn kind(key: &str) -> Option<&str> {
    let mut fields = BTreeMap::new();
    for field in key.strip_prefix('\x01')?.split('\x01') {
        let (name, value) = field.split_once('\x02')?;
        if name.is_empty() || fields.insert(name, value).is_some() {
            return None;
        }
    }
    fields.get("l")?.parse::<u32>().ok()?;
    fields.get("f")?;
    let page = fields.get("page")?.strip_prefix("v_")?.split('/').next()?;
    if page.is_empty() || fields.get("t").is_some_and(|t| *t != page) {
        return None;
    }
    Some(page)
}

impl Database {
    pub fn parse(dat: &str) -> Result<Self, &'static str> {
        let mut lines = dat.lines();
        if lines.next() != Some(HEADER) {
            return Err("missing or unknown coverage header");
        }
        let mut points = BTreeMap::new();
        for line in lines {
            let (key, count) = line
                .strip_prefix("C '")
                .and_then(|s| s.rsplit_once("' "))
                .ok_or("invalid coverage record")?;
            kind(key).ok_or("invalid coverage point")?;
            let hits = count.parse().map_err(|_| "invalid hit count")?;
            if points.insert(key.to_string(), hits).is_some() {
                return Err("duplicate coverage point");
            }
        }
        if points.is_empty() {
            return Err("empty coverage database");
        }
        Ok(Self(points))
    }

    /// Only combine cases of one build. Reject a partial inventory even
    /// when its remaining points are all hit.
    pub fn merge(&mut self, other: Self) -> Result<(), &'static str> {
        if !self.0.keys().eq(other.0.keys()) {
            return Err("coverage inventories differ");
        }
        for (a, b) in self.0.values_mut().zip(other.0.into_values()) {
            *a = a.checked_add(b).ok_or("coverage counter overflow")?;
        }
        Ok(())
    }

    pub fn render(&self) -> String {
        let mut dat = format!("{HEADER}\n");
        for (key, hits) in &self.0 {
            writeln!(dat, "C '{key}' {hits}").unwrap();
        }
        dat
    }

    /// An absent metric has no denominator. Never convert that to 100%.
    pub fn code(&self) -> BTreeMap<String, Counts> {
        let mut counts = BTreeMap::<String, Counts>::new();
        for (key, hits) in &self.0 {
            let metric = kind(key).unwrap();
            if matches!(
                metric,
                "line" | "branch" | "toggle" | "fsm" | "fsm_state" | "fsm_arc"
            ) {
                let c = counts.entry(metric.into()).or_default();
                c.total += 1;
                c.covered += usize::from(*hits > 0);
            }
        }
        counts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(n: u32, hits: u64) -> String {
        format!("C '\x01f\x02test.sv\x01l\x02{n}\x01page\x02v_branch/dut' {hits}\n")
    }
    #[test]
    fn union_counts_points_once() {
        let db =
            |a, b| Database::parse(&format!("{HEADER}\n{}{}", point(1, a), point(2, b))).unwrap();
        let mut left = db(1, 0);
        assert_eq!(
            left.code()["branch"],
            Counts {
                covered: 1,
                total: 2
            }
        );
        left.merge(db(3, 1)).unwrap();
        assert_eq!(
            left.code()["branch"],
            Counts {
                covered: 2,
                total: 2
            }
        );
        assert!(left.render().contains(&point(1, 4)));
        assert_eq!(Database::parse(&left.render()).unwrap().code(), left.code());
        assert!(left.merge(db(u64::MAX, 0)).is_err());
    }
    #[test]
    fn refuse_incomplete_or_inconsistent_data() {
        let raw = format!("{HEADER}\n{}", point(1, 0));
        for bad in [
            String::new(),
            HEADER.into(),
            format!("{raw}broken"),
            format!("{raw}{}", point(1, 0)),
            raw.replace("' 0", "' -1"),
        ] {
            assert!(Database::parse(&bad).is_err());
        }
        let mut db = Database::parse(&raw).unwrap();
        assert!(
            db.merge(Database::parse(&format!("{raw}{}", point(2, 1))).unwrap())
                .is_err()
        );
    }
}
