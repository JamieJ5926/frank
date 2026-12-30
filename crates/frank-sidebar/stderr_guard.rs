use std::io::{self, Write};

pub fn log(message: &str) -> io::Result<()> {
    writeln!(io::stderr().lock(), "{message}")
}
