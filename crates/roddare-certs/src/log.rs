macro_rules! log {
    ($($arg:tt)*) => {
        eprintln!("roddare-certs: {}", format_args!($($arg)*))
    };
}
