//! Consolidated unit tests for the `lp` crate.
//! Generated from the per-module test files; each nested module keeps
//! the imports of the module it used to sit beside.

mod source_tests {

    #![allow(unused_imports)]
    use crate::source::*;
    use std::fs;
    use std::path::Path;
    use crate::cli::Source;

        #[test]
        fn small_ranges_expand() {
            assert_eq!(literal_values("3").unwrap(), vec!["0", "1", "2", "3"]);
            assert_eq!(literal_values("1..=3").unwrap(), vec!["1", "2", "3"]);
            assert_eq!(literal_values("1..3").unwrap(), vec!["1", "2"]);
            assert!(literal_values("5..2").unwrap().is_empty());
            assert!(literal_values("2..2").unwrap().is_empty());
            assert!(literal_values("-2").unwrap().is_empty());
        }

        /// An enormous range must be refused, not collected (it used to OOM).
        #[test]
        fn huge_ranges_are_refused() {
            assert!(literal_values("9223372036854775807").is_err());
            assert!(literal_values("0..=2000000").is_err());
            assert!(literal_values("-9223372036854775808..=9223372036854775807").is_err());
            // Exactly at the limit still works.
            assert_eq!(literal_values("0..1000000").unwrap().len(), MAX_RANGE as usize);
        }

        /// Command sources use the platform shell (`cmd` on Windows, `sh` on
        /// Unix) instead of spawning `cmd` everywhere.
        #[test]
        fn command_sources_run_on_this_platform() {
            let values = values(&Source::Command("echo lp-probe".into())).expect("command runs");
            assert!(values.iter().any(|v| v == "lp-probe"), "values: {values:?}");
        }
}

