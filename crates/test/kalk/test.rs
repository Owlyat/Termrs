//! Consolidated unit tests for the `kalk` crate.
//! Generated from the per-module test files; each nested module keeps
//! the imports of the module it used to sit beside.

mod crate_tests {

    #![allow(unused_imports)]
    use crate::*;
    use std::io::{self, BufRead, IsTerminal};

        #[test]
        fn basic_arithmetic() {
            // (output, exit_code); plain numbers always exit 0.
            assert_eq!(eval_expr("1+1").unwrap().unwrap(), ("2".to_string(), 0));
            assert_eq!(eval_expr("3-2").unwrap().unwrap(), ("1".to_string(), 0));
            assert_eq!(eval_expr("2*3").unwrap().unwrap(), ("6".to_string(), 0));
            assert_eq!(eval_expr("7/2").unwrap().unwrap(), ("3.5".to_string(), 0));
            assert_eq!(
                eval_expr("2^10").unwrap().unwrap(),
                ("1024".to_string(), 0)
            );
            assert_eq!(
                eval_expr("(1+2)*3").unwrap().unwrap(),
                ("9".to_string(), 0)
            );
            // Modulo is arithmetic.
            assert_eq!(eval_expr("5 % 2").unwrap().unwrap(), ("1".to_string(), 0));
        }

        #[test]
        fn comparisons_shell_style() {
            // 0 = true, 1 = false.
            assert_eq!(eval_expr("1>2").unwrap().unwrap(), ("1".to_string(), 1));
            assert_eq!(eval_expr("2==2").unwrap().unwrap(), ("0".to_string(), 0));
            assert_eq!(eval_expr("2 != 2").unwrap().unwrap(), ("1".to_string(), 1));
            assert_eq!(eval_expr("1 < 2").unwrap().unwrap(), ("0".to_string(), 0));
            assert_eq!(eval_expr("2 >= 2").unwrap().unwrap(), ("0".to_string(), 0));
            assert_eq!(eval_expr("3 <= 2").unwrap().unwrap(), ("1".to_string(), 1));
            // Single `=` is an alias for `==`.
            assert_eq!(eval_expr("2=2").unwrap().unwrap(), ("0".to_string(), 0));
            // Modulo predicate for even/odd filtering.
            assert_eq!(
                eval_expr("4 % 2 == 0").unwrap().unwrap(),
                ("0".to_string(), 0)
            );
            assert_eq!(
                eval_expr("5 % 2 == 0").unwrap().unwrap(),
                ("1".to_string(), 1)
            );
        }

        #[test]
        fn logic_ops() {
            // 0 true, non-zero false: `1>2` is false(1), `2==2` is true(0).
            assert_eq!(
                eval_expr("(1>2) || (2==2)").unwrap().unwrap(),
                ("0".to_string(), 0)
            );
            assert_eq!(
                eval_expr("(1>2) && (2==2)").unwrap().unwrap(),
                ("1".to_string(), 1)
            );
            assert_eq!(eval_expr("!(1>2)").unwrap().unwrap(), ("0".to_string(), 0));
            assert_eq!(eval_expr("!0").unwrap().unwrap(), ("1".to_string(), 1));
        }

        #[test]
        fn functions_and_consts() {
            assert_eq!(
                eval_expr("sqrt(16)").unwrap().unwrap(),
                ("4".to_string(), 0)
            );
            assert_eq!(eval_expr("sin(0)").unwrap().unwrap(), ("0".to_string(), 0));
        }

        #[test]
        fn empty_is_skipped() {
            assert!(eval_expr("").is_none());
            assert!(eval_expr("   ").is_none());
        }

        #[test]
        fn invalid_is_error() {
            assert!(eval_expr("1+").unwrap().is_err());
        }

        /// A huge run of `!` used to recurse until the stack overflowed (abort).
        #[test]
        fn deeply_nested_is_an_error_not_a_crash() {
            let deep = "!".repeat(10_000);
            assert!(eval_expr(&deep).unwrap().is_err());
            let parens = format!("{}0{}", "(".repeat(5_000), ")".repeat(5_000));
            assert!(eval_expr(&parens).is_some(), "must evaluate or error, not crash");
            // Normal nesting still evaluates.
            assert_eq!(eval_expr("!(!0)").unwrap().unwrap(), ("0".to_string(), 0));
        }
}

