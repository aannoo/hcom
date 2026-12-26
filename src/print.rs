//! `print!`, `println!`, `eprint!` and `eprintln!` for the whole crate.
//!
//! The std versions panic once the reader is gone, so `hcom kill a b | head -1`
//! died after its first line and never reached `b`. These drop the output
//! instead: the command finishes its work and exits with its own code.
//!
//! Code that must know whether output arrived (message delivery, `events`
//! streaming) writes to `stdout()` directly and checks the result.

use std::fmt::Arguments;
use std::io::{ErrorKind, Write};

pub(crate) fn write(mut stream: impl Write, name: &str, args: Arguments<'_>) {
    match stream.write_fmt(args) {
        Err(e) if e.kind() != ErrorKind::BrokenPipe => panic!("failed printing to {name}: {e}"),
        _ => {}
    }
}

macro_rules! print {
    ($($arg:tt)*) => {
        $crate::print::write(::std::io::stdout(), "stdout", ::std::format_args!($($arg)*))
    };
}

macro_rules! println {
    () => { print!("\n") };
    ($($arg:tt)*) => { print!("{}\n", ::std::format_args!($($arg)*)) };
}

macro_rules! eprint {
    ($($arg:tt)*) => {
        $crate::print::write(::std::io::stderr(), "stderr", ::std::format_args!($($arg)*))
    };
}

macro_rules! eprintln {
    () => { eprint!("\n") };
    ($($arg:tt)*) => { eprint!("{}\n", ::std::format_args!($($arg)*)) };
}
