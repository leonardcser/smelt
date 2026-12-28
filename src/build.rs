//! The identity that the build script gave this binary.

use smelt_core::build_info::BuildInfo;

pub const INFO: BuildInfo = BuildInfo {
    version: env!("CARGO_PKG_VERSION"),
    sha: known(env!("SMELT_BUILD_SHA")),
    order: match known(env!("SMELT_BUILD_ORDER")) {
        Some(order) => Some(number(order)),
        None => None,
    },
    date: known(env!("SMELT_BUILD_DATE")),
    target: known(env!("SMELT_TARGET")),
    tag: known(env!("SMELT_BUILD_TAG")),
    commits: number(env!("SMELT_BUILD_COMMITS")),
    dirty: matches!(env!("SMELT_BUILD_DIRTY").as_bytes(), b"1"),
    published: matches!(env!("SMELT_BUILD_PUBLISHED").as_bytes(), b"1"),
    display: env!("SMELT_DISPLAY"),
};

const fn known(value: &'static str) -> Option<&'static str> {
    match value.as_bytes() {
        b"" | b"unknown" => None,
        _ => Some(value),
    }
}

const fn number(digits: &str) -> u32 {
    let digits = digits.as_bytes();
    let (mut value, mut at) = (0, 0);
    while at < digits.len() {
        value = value * 10 + (digits[at] - b'0') as u32;
        at += 1;
    }
    value
}
