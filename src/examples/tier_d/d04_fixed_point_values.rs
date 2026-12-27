//! # D04 — Use deterministic fixed-point values
//!
//! **Goal:** calculate distance from speed and time using checked multiplication.
//!
//! ```
//! use moirai::Q16;
//!
//! let speed = Q16::try_from_f32(1.5).unwrap();
//! let seconds = Q16::from_i32(2).unwrap();
//! let distance = speed.checked_mul(seconds).unwrap();
//!
//! assert_eq!(distance, Q16::from_i32(3).unwrap());
//! assert_eq!(distance.to_f32(), 3.0);
//! assert!(Q16::ONE.checked_div(Q16::ZERO).is_err());
//! ```
//!
//! Use `checked_mul` to detect an out-of-range result or `saturating_mul` to
//! clamp it. Division by zero returns an error even with `saturating_div`.

#![cfg_attr(
    feature = "testkit",
    doc = "**Next:** continue with [`d05_deterministic_replay`](super::d05_deterministic_replay), or return to [`crate::examples`] for the tier index."
)]
#![cfg_attr(
    not(feature = "testkit"),
    doc = "**Next:** enable `testkit` to unlock the deterministic replay lesson, or return to [`crate::examples`] for the tier index."
)]
