// SPDX-License-Identifier: GPL-3.0-only

//! The apps speak English and Czech. Every text is written in both languages at
//! the place where it is used: `t("Open", "Otevřít")`.

use std::sync::atomic::{AtomicBool, Ordering};

static CZECH: AtomicBool = AtomicBool::new(false);

pub fn set_czech(czech: bool) {
    CZECH.store(czech, Ordering::Relaxed);
}

pub fn is_czech() -> bool {
    CZECH.load(Ordering::Relaxed)
}

pub fn t(english: &'static str, czech: &'static str) -> &'static str {
    if is_czech() { czech } else { english }
}
