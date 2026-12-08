/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Process-wide counts of Rust JS_IsDomStub calls.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::panic::Location;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

type CallSite = (&'static str, u32, u32);

static COUNTS: Mutex<BTreeMap<CallSite, u64>> = Mutex::new(BTreeMap::new());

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

pub(super) fn record(site: &'static Location<'static>) {
    if CSV_PATH.is_some() {
        let mut counts = COUNTS.lock().unwrap_or_else(|error| error.into_inner());
        *counts
            .entry((site.file(), site.line(), site.column()))
            .or_default() += 1;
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
    writeln!(csv, "file,line,column,count")?;
    let mut total = 0;
    for (&(file, line, column), &count) in &*counts {
        writeln!(
            csv,
            "\"{}\",{line},{column},{count}",
            file.replace('"', "\"\"")
        )?;
        total += count;
    }
    writeln!(csv, "total,,,{total}")?;
    csv.flush()
}
