/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Process-wide counts of Rust JS_IsDomStub return values by call site.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::panic::Location;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

type CallSite = (&'static str, u32, u32);

#[derive(Default)]
struct Counts {
    true_count: u64,
    false_count: u64,
}

static COUNTS: Mutex<BTreeMap<CallSite, Counts>> = Mutex::new(BTreeMap::new());

static CSV_PATH: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
    let path = std::env::var_os("CHECK_COUNT_CSV")?;
    if unsafe { libc::atexit(write_at_exit) } != 0 {
        log::error!("Failed to register the JS_IsDomStub CSV exit handler");
        return None;
    }
    Some(PathBuf::from(path))
});

pub(super) fn init() {
    LazyLock::force(&CSV_PATH);
}

pub(super) fn record(site: &'static Location<'static>, is_stub: bool) {
    if CSV_PATH.is_some() {
        let mut counts = COUNTS.lock().unwrap_or_else(|error| error.into_inner());
        let counts = counts
            .entry((site.file(), site.line(), site.column()))
            .or_default();
        if is_stub {
            counts.true_count += 1;
        } else {
            counts.false_count += 1;
        }
    }
}

extern "C" fn write_at_exit() {
    if let Some(path) = CSV_PATH.as_deref() {
        if let Err(error) = write_csv(path) {
            log::error!(
                "Failed to write JS_IsDomStub counts to {}: {error}",
                path.display()
            );
        }
    }
}

fn write_csv(path: &Path) -> io::Result<()> {
    let counts = COUNTS.lock().unwrap_or_else(|error| error.into_inner());
    let mut csv = BufWriter::new(File::create(path)?);
    writeln!(csv, "file,line,column,count,true_count,false_count")?;
    let mut total_true = 0;
    let mut total_false = 0;
    for (&(file, line, column), counts) in &*counts {
        let Counts {
            true_count,
            false_count,
        } = *counts;
        let count = true_count + false_count;
        writeln!(
            csv,
            "\"{}\",{line},{column},{count},{true_count},{false_count}",
            file.replace('"', "\"\"")
        )?;
        total_true += true_count;
        total_false += false_count;
    }
    let total = total_true + total_false;
    writeln!(csv, "total,,,{total},{total_true},{total_false}")?;
    csv.flush()
}
