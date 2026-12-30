//! `print!`, `println!` and `eprintln!` of our own, in place of std's: std's end the program when
//! nobody reads them any more (`wasl bin list | head -1`). These drop what cannot be delivered, and
//! the command finishes and its exit code says how it went. Stopping at the first lost line would
//! leave a command that changes something half done.

use std::io::{ErrorKind, Write};

pub fn out(args: std::fmt::Arguments<'_>) {
    // Anything else (a full disk under `> file`) still ends the command, as it did.
    if let Err(e) = std::io::stdout().write_fmt(args)
        && e.kind() != ErrorKind::BrokenPipe
    {
        panic!("failed printing to stdout: {e}");
    }
}

pub fn err(args: std::fmt::Arguments<'_>) {
    let _ = std::io::stderr().write_fmt(args);
}

macro_rules! print {
    ($($arg:tt)*) => {
        $crate::print::out(format_args!($($arg)*))
    };
}

macro_rules! println {
    () => {
        $crate::print::out(format_args!("\n"))
    };
    ($($arg:tt)*) => {
        $crate::print::out(format_args!("{}\n", format_args!($($arg)*)))
    };
}

macro_rules! eprintln {
    ($($arg:tt)*) => {
        $crate::print::err(format_args!("{}\n", format_args!($($arg)*)))
    };
}
