use std::sync::OnceLock;

pub fn debug_enabled() -> bool {
    static DEBUG: OnceLock<bool> = OnceLock::new();
    *DEBUG.get_or_init(|| std::env::var_os("REACH_DEBUG").is_some_and(|v| !v.is_empty() && v != "0"))
}

#[macro_export]
macro_rules! info {
    ($($t:tt)*) => { eprintln!("reach: {}", format!($($t)*)) };
}

#[macro_export]
macro_rules! debug {
    ($($t:tt)*) => {
        if $crate::log::debug_enabled() { eprintln!("reach[debug]: {}", format!($($t)*)) }
    };
}
