// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! The FPGA flow's HTML reports: a page per job with what it ran and its
//! steps, and an index of the flow's jobs. Everything shown comes from the
//! jobs' result files.

use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::{FpgaResult, NAME, RESULT_SCHEMA};
use crate::report::{self, JOB_REPORT, Links, Written, badge, escape, facts};

/// A result file's content, checked to be one this doris can report on.
pub fn parse(json: &[u8]) -> Result<FpgaResult> {
    #[derive(serde::Deserialize)]
    struct Header {
        schema: String,
    }
    let header: Header = serde_json::from_slice(json).context("not a result file")?;
    if header.schema != RESULT_SCHEMA {
        bail!(
            "its schema is `{}`, and this doris reports on `{RESULT_SCHEMA}`",
            header.schema
        );
    }
    Ok(serde_json::from_slice(json)?)
}

/// One job's page.
pub fn job_page(r: &FpgaResult, links: &Links) -> String {
    let mut b = String::new();
    if let Some(index) = links.index {
        let _ = writeln!(
            b,
            "<div class=\"crumbs\"><a href=\"{}\">FPGA results</a> / {}</div>",
            escape(index),
            escape(&r.dut)
        );
    }
    let _ = writeln!(
        b,
        "<h1>FPGA results: {} {}</h1>",
        escape(&r.dut),
        badge(&r.outcome)
    );

    let mut items: Vec<(&str, String)> = vec![("Job", escape(&r.job))];
    items.push(("Board", escape(&r.board)));
    items.push(("Timestamp", escape(&r.timestamp)));
    if let Some(rev) = &r.revision {
        items.push(("Revision", report::revision(rev)));
    }
    if let Some(s) = &r.snapshot {
        items.push(("Snapshot", report::revision(&s.commit)));
        items.push(("Base", report::revision(&s.base)));
        items.push(("Bundle", crate::gc::size(s.bytes)));
    }
    if let Some(until) = &r.until {
        items.push(("Stopped after", escape(until)));
    }
    b.push_str(&facts(&items));
    if let Some(m) = &r.message {
        let _ = writeln!(b, "<div class=\"message\">{}</div>", escape(m));
    }

    b.push_str(&report::steps_section(&r.steps, links));
    report::page(
        &format!("FPGA: {} ({})", r.dut, r.outcome),
        &b,
        &report::footer(&r.produced_by, &r.schema),
    )
}

/// An index of jobs: one row per job, each linking to `href`, its page.
/// `about` is facts about what the jobs have in common, with HTML values,
/// and `note` is text shown under the table.
pub fn index_page(
    title: &str,
    about: &[(&str, String)],
    note: &str,
    jobs: &[(String, &FpgaResult)],
) -> String {
    let mut b = format!("<h1>{}</h1>\n", escape(title));
    let outcomes = |outcome: &str| jobs.iter().filter(|(_, r)| r.outcome == outcome).count();
    let mut items = about.to_vec();
    items.extend([
        ("Jobs", jobs.len().to_string()),
        ("Passed", outcomes("passed").to_string()),
        ("Failed", outcomes("failed").to_string()),
        (
            "Other",
            (jobs.len() - outcomes("passed") - outcomes("failed")).to_string(),
        ),
    ]);
    b.push_str(&facts(&items));
    b.push_str(
        "<div class=\"scroll\"><table>\n<tr><th>Design</th><th>Board</th><th>Outcome</th>\
         <th>Snapshot</th><th>Timestamp</th></tr>\n",
    );
    for (href, r) in jobs {
        let _ = writeln!(
            b,
            "<tr><td><a href=\"{}\">{}</a></td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            escape(href),
            escape(&r.dut),
            escape(&r.board),
            badge(&r.outcome),
            r.snapshot
                .as_ref()
                .map(|s| report::revision(&s.commit))
                .unwrap_or_default(),
            escape(&r.timestamp),
        );
    }
    let _ = writeln!(b, "</table></div>\n<p class=\"muted\">{}</p>", escape(note));
    let footer = jobs
        .first()
        .map(|(_, r)| report::footer(&r.produced_by, &r.schema))
        .unwrap_or_default();
    report::page(title, &b, &footer)
}

/// The index of one past run's jobs. `title` and `about` head it.
pub fn run_index(title: &str, about: &[(&str, String)], jobs: &[&FpgaResult]) -> String {
    let rows: Vec<(String, &FpgaResult)> = jobs
        .iter()
        .map(|r| (format!("{}/{JOB_REPORT}", report::dir_name(&r.job)), *r))
        .collect();
    index_page(title, about, "The jobs of one run.", &rows)
}

/// The flow's index: the latest result of each job in `flow_dir`.
pub fn latest_index(flow_dir: &Path) -> Result<report::Index> {
    let (results, warnings) = report::load(flow_dir, parse);
    if results.is_empty() {
        bail!(
            "no FPGA result to report on in {}; `doris run fpga` writes them",
            flow_dir.display()
        );
    }
    let rows: Vec<(String, &FpgaResult)> = results
        .iter()
        .map(|(dir, r)| {
            let name = dir.file_name().unwrap_or_default().to_string_lossy();
            (format!("{name}/{JOB_REPORT}"), r)
        })
        .collect();
    let note = "Each row is the latest result of that job. Jobs are not necessarily from the \
                same run: compare the snapshots and timestamps.";
    let about = report::latest_about(flow_dir);
    Ok((index_page("FPGA results", &about, note, &rows), warnings))
}

/// The page of the job whose directory is `job_dir`, from its result file.
pub fn latest_job(job_dir: &Path) -> Result<String> {
    let file = job_dir.join("result.json");
    let json = fs::read(&file).with_context(|| format!("reading {}", file.display()))?;
    let r = parse(&json).with_context(|| file.display().to_string())?;
    let links = Links {
        index: Some("../report.html"),
        job_dir: Some(job_dir),
        step_files: report::step_logs(job_dir, &r.steps),
    };
    Ok(job_page(&r, &links))
}

/// Write the page of each job named in `designs`, or of every job if it is
/// empty, and the flow's index of all jobs.
pub fn write(flow_dir: &Path, designs: &[String]) -> Result<Written> {
    let index = latest_index(flow_dir)?;
    let (results, _) = report::load(flow_dir, parse);
    let jobs: Vec<(PathBuf, String)> = results.into_iter().map(|(dir, r)| (dir, r.dut)).collect();
    report::write(NAME, flow_dir, designs, &jobs, latest_job, index)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RESULT: &str = r#"{
        "schema": "dv/fpga-result/1", "dut": "top<1>", "board": "cw340",
        "produced_by": "doris 0.1.0", "timestamp": "2026-12-22T10:00:00Z",
        "job": "fpga/top@cw340", "outcome": "passed",
        "snapshot": {"commit": "479bc73ffb3ea3ab84bc98cf8cbe26ae5ff6b09c",
                     "base": "338fcf43bd19ae94eafb0c7e532df11a8cdcf257", "bytes": 2048},
        "steps": [{"name": "snapshot", "outcome": "passed", "seconds": 1.5, "cached": false}]
    }"#;

    #[test]
    fn a_job_page_shows_the_snapshot_and_escapes() {
        let r = parse(RESULT.as_bytes()).unwrap();
        let page = job_page(&r, &Links::default());
        assert!(page.contains("FPGA results: top&lt;1&gt;"));
        assert!(page.contains("<b>Board</b>cw340"));
        assert!(page.contains("479bc73"));
        assert!(page.contains("<b>Bundle</b>"));
        let index = run_index("Run", &[], &[&r]);
        assert!(
            index.contains("href=\"fpga_top@cw340/report.html\""),
            "{index}"
        );
    }

    #[test]
    fn another_flows_result_is_refused() {
        let Err(e) = parse(br#"{"schema": "dv/lint-result/1"}"#) else {
            panic!("a lint result was read as an FPGA one");
        };
        assert!(e.to_string().contains("dv/fpga-result/1"), "{e}");
    }
}
