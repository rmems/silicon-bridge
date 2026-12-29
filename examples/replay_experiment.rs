// SPDX-License-Identifier: MIT OR Apache-2.0
//! Validate and decode recorded UART experiments offline, emitting observed.json.

use std::{env, fs::File, io};

fn main() -> io::Result<()> {
    let path = env::args_os().nth(1).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected path to recorded experiment",
        )
    })?;
    let trace = silicon_bridge::experiment::replay(File::open(path)?)?;
    serde_json::to_writer(io::stdout().lock(), &trace)?;
    Ok(())
}
