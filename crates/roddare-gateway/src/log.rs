macro_rules! log {
    ($($arg:tt)*) => {
        eprintln!("roddare-gateway: {}", format_args!($($arg)*))
    };
}
