//! Consolidated unit tests for the `piper` crate.
//! Generated from the per-module test files; each nested module keeps
//! the imports of the module it used to sit beside.

mod crate_tests {

    #![allow(unused_imports)]
    use crate::*;
    use std::io::{IsTerminal, Read, Write};

        fn args(v: &[&str]) -> Vec<String> {
            v.iter().map(|s| s.to_string()).collect()
        }

        #[test]
        fn bare_bang_detection() {
            assert!(is_bare_bang(&args(&["$!"])));
            assert!(is_bare_bang(&args(&["${!}"])));
            assert!(is_bare_bang(&args(&["%!%"])));
            assert!(!is_bare_bang(&args(&["echo", "$!"])));
            assert!(!is_bare_bang(&args(&["$@", "$!"])));
            assert!(!is_bare_bang(&args(&["$1"])));
        }

        #[test]
        fn resolve_prefers_pipe_over_cache() {
            assert_eq!(
                resolve_input(b"new".to_vec(), Some(b"old".to_vec())),
                b"new".to_vec()
            );
            assert_eq!(
                resolve_input(vec![], Some(b"old".to_vec())),
                b"old".to_vec()
            );
            assert!(resolve_input(vec![], None).is_empty());
        }
}

mod parse_tests {

    #![allow(unused_imports)]
    use crate::parse::*;

        #[test]
        fn splits_flat_words() {
            let p = parse_input("1 2 3\nhello world ___ ___\n");
            assert_eq!(p.lines.len(), 2);
            assert_eq!(p.words, vec!["1", "2", "3", "hello", "world", "___", "___"]);
        }

        #[test]
        fn keeps_quoted_span() {
            assert_eq!(split_args(r#"a "b c" d"#), vec!["a", r#""b c""#, "d"]);
        }

        #[test]
        fn nul_is_line_break_not_part_of_word() {
            // `grep -z/--null-data` emits `match\0`; the NUL must not
            // stick to the word (it would break process spawning).
            let p = parse_input("https://example.com/one-piece\0");
            assert_eq!(p.words, vec!["https://example.com/one-piece"]);
            assert_eq!(p.lines, vec!["https://example.com/one-piece"]);
            let p = parse_input("a\0b\0");
            assert_eq!(p.words, vec!["a", "b"]);
        }
}

mod run_tests {

    #![allow(unused_imports)]
    use crate::run::*;
    use std::path::PathBuf;
    use std::process::Command;
    use crate::parse::Parsed;

        fn scratch_path(name: &str) -> PathBuf {
            std::env::temp_dir().join(format!("piper-test-{}-{name}", std::process::id()))
        }

        #[test]
        fn recall_slot_roundtrip_and_overwrite() {
            let p = scratch_path("recall");
            // Missing file -> None.
            assert!(load_last_output_from(&p).is_none());
            save_last_output_to(&p, b"https://example.com/one-piece\0");
            // Raw bytes preserved exactly (NUL kept in the slot).
            assert_eq!(
                load_last_output_from(&p).as_deref(),
                Some(b"https://example.com/one-piece\0".as_slice())
            );
            // Overwrite replaces previous content.
            save_last_output_to(&p, b"second");
            assert_eq!(
                load_last_output_from(&p).as_deref(),
                Some(b"second".as_slice())
            );
            std::fs::remove_file(&p).ok();
        }
}

mod substitute_tests {

    #![allow(unused_imports)]
    use crate::substitute::*;
    use crate::parse::Parsed;

        fn data() -> Parsed {
            Parsed {
                lines: vec!["1 2 3".into(), "hello world ___".into()],
                words: vec!["1", "2", "3", "hello", "world", "___"]
                    .into_iter()
                    .map(String::from)
                    .collect(),
            }
        }

        #[test]
        fn batch_numbered_and_all() {
            let d = data();
            assert_eq!(substitute_arg("%1% %2% %6%", &d), "1 2 ___");
            assert_eq!(substitute_arg("[%*%]", &d), "[1 2 3 hello world ___]");
            assert_eq!(substitute_arg("%%%1%%%", &d), "%1%");
        }

        #[test]
        fn batch_lines_case_insensitive() {
            let d = data();
            assert_eq!(substitute_arg("%line2%", &d), "hello world ___");
            assert_eq!(substitute_arg("%LINE_1%", &d), "1 2 3");
        }

        #[test]
        fn unix_numbered_and_all() {
            let d = data();
            assert_eq!(substitute_arg("$1-$2-$6", &d), "1-2-___");
            assert_eq!(substitute_arg("${1} ${@} ${*}", &d), "1 1 2 3 hello world ___ 1 2 3 hello world ___");
            assert_eq!(substitute_arg("$@ and $*", &d), "1 2 3 hello world ___ and 1 2 3 hello world ___");
        }

        #[test]
        fn unix_lines_and_passthrough() {
            let d = data();
            assert_eq!(substitute_arg("$line2 ${LINE_1}", &d), "hello world ___ 1 2 3");
            // Env refs are translated to the host shell's syntax.
            #[cfg(target_os = "windows")]
            {
                assert_eq!(substitute_arg("$HOME stays", &d), "%USERPROFILE% stays");
                assert_eq!(substitute_arg("%PATH% stays", &d), "%PATH% stays");
            }
            #[cfg(not(target_os = "windows"))]
            {
                assert_eq!(substitute_arg("$HOME stays", &d), "$HOME stays");
                assert_eq!(substitute_arg("%PATH% stays", &d), "$PATH stays");
            }
            assert_eq!(substitute_arg("$$1", &d), "$1");
        }

        #[test]
        fn env_refs_use_host_syntax_and_aliases() {
            let d = data();
            #[cfg(target_os = "windows")]
            {
                assert_eq!(substitute_arg("$HOME", &d), "%USERPROFILE%");
                assert_eq!(substitute_arg("${HOME}/x", &d), "%USERPROFILE%/x");
                assert_eq!(substitute_arg("$USER", &d), "%USERNAME%");
                assert_eq!(substitute_arg("$TMPDIR/x", &d), "%TEMP%/x");
                assert_eq!(substitute_arg("$PWD", &d), "%CD%");
                // Native batch syntax and escapes are left alone.
                assert_eq!(substitute_arg("%PATH%", &d), "%PATH%");
                assert_eq!(substitute_arg("$$HOME", &d), "$HOME");
            }
            #[cfg(not(target_os = "windows"))]
            {
                assert_eq!(substitute_arg("$HOME", &d), "$HOME");
                assert_eq!(substitute_arg("${HOME}/x", &d), "${HOME}/x");
                assert_eq!(substitute_arg("%USERPROFILE%", &d), "$HOME");
                assert_eq!(substitute_arg("%USERNAME%", &d), "$USER");
                assert_eq!(substitute_arg("%TEMP%/x", &d), "$TMPDIR/x");
                assert_eq!(substitute_arg("%CD%", &d), "$PWD");
                // Native dollar syntax and escapes are left alone.
                assert_eq!(substitute_arg("$PATH", &d), "$PATH");
                assert_eq!(substitute_arg("%%USERPROFILE%%", &d), "%USERPROFILE%");
                // Not an env var: literal percent text survives.
                assert_eq!(substitute_arg("printf %s %-5s", &d), "printf %s %-5s");
            }
        }

        #[test]
        fn missing_index_is_empty() {
            let d = data();
            assert_eq!(substitute_arg("[%9%][$9]", &d), "[][]");
        }

        /// Multi-byte text right after a placeholder used to panic in the `=(`
        /// look-ahead (`s[next..next + 2]` not on a char boundary).
        #[test]
        fn multibyte_after_placeholder_does_not_panic() {
            let d = data();
            assert_eq!(substitute_arg("$1日本", &d), "1日本");
            assert_eq!(substitute_arg("%1%€", &d), "1€");
            assert_eq!(substitute_arg("$1a€", &d), "1a€");
            assert_eq!(substitute_arg("$@é", &d), "1 2 3 hello world ___é");
        }

        /// `line0` is not a line: it must pass through, not underflow `n - 1`.
        #[test]
        fn line_zero_passes_through() {
            let d = data();
            assert_eq!(substitute_arg("$line0", &d), "$line0");
            assert_eq!(substitute_arg("${line0}", &d), "${line0}");
            assert_eq!(substitute_arg("%line0%", &d), "%line0%");
        }

        #[test]
        fn bang_is_all_words_alias() {
            let d = data();
            assert_eq!(substitute_arg("$!", &d), "1 2 3 hello world ___");
            assert_eq!(substitute_arg("${!}", &d), "1 2 3 hello world ___");
            assert_eq!(substitute_arg("%!%", &d), "1 2 3 hello world ___");
            assert_eq!(substitute_arg("echo $!", &d), "echo 1 2 3 hello world ___");
        }

        #[test]
        fn paren_extraction_ignores_quotes_and_nesting() {
            let s = "=(awk '{print $2}')";
            assert_eq!(extract_paren(s, 1), Some(("awk '{print $2}'".into(), s.len())));
            let s = "=(sed 's/(a)/(b)/')";
            assert_eq!(
                extract_paren(s, 1),
                Some(("sed 's/(a)/(b)/'".into(), s.len()))
            );
            let s = "=(echo (hi))";
            assert_eq!(extract_paren(s, 1), Some(("echo (hi)".into(), s.len())));
            assert_eq!(extract_paren("=(unclosed", 1), None);
            assert_eq!(
                try_transform_suffix("$1=(cat)", 2),
                Some(("cat".into(), "$1=(cat)".len()))
            );
            assert_eq!(try_transform_suffix("$1", 2), None);
            // `$$` / `%%` escapes never carry a transform.
            assert_eq!(
                substitute_arg_with_stdin("$$=(cat)", &data(), b"in"),
                "$=(cat)"
            );
        }

        #[test]
        fn transform_replaces_only_its_own_occurrence() {
            // Portable stdin-echo: `cat` (unix) / `more` (windows).
            #[cfg(target_os = "windows")]
            const ECHO_STDIN: &str = "more";
            #[cfg(not(target_os = "windows"))]
            const ECHO_STDIN: &str = "cat";
            let d = Parsed {
                lines: vec!["hello hello".into()],
                words: vec!["hello".into(), "hello".into()],
            };
            let tpl = format!("$1=({ECHO_STDIN})");
            // First occurrence transformed (full stdin), second kept as word.
            assert_eq!(
                substitute_arg_with_stdin(&format!("{tpl} $1"), &d, b"hello hello\n"),
                "hello hello hello"
            );
            // Inner `$2` must not be expanded by piper.
            assert_eq!(
                substitute_arg_with_stdin("$1=(echo hi)", &d, b"hello hello\n"),
                "hi"
            );
            // Batch style too.
            let tpl3 = format!("%1%=({ECHO_STDIN})");
            assert_eq!(
                substitute_arg_with_stdin(&format!("{tpl3} %1%"), &d, b"hello hello\n"),
                "hello hello hello"
            );
            // Empty `()` -> empty, other occurrence untouched.
            assert_eq!(
                substitute_arg_with_stdin("$1=() $1", &d, b"hello hello\n"),
                " hello"
            );
            // Unbalanced keeps placeholder value + literal rest.
            assert_eq!(
                substitute_arg_with_stdin("$1=(cat", &d, b"hello hello\n"),
                "hello=(cat"
            );
        }

        #[test]
        fn inner_expands_bare_but_protects_single_quotes() {
            let d = data(); // words: 1 2 3 hello world ___
            // Bare placeholders resolve from the same piped input.
            assert_eq!(expand_inner("kalk $1*5", &d), "kalk 1*5");
            assert_eq!(expand_inner("echo $2 %3% $@", &d), "echo 2 3 1 2 3 hello world ___");
            // Double-quoted placeholders expand too.
            assert_eq!(expand_inner("echo \"$1\"", &d), "echo \"1\"");
            // Single-quoted spans stay verbatim for the child shell.
            assert_eq!(expand_inner("awk '{print $2}'", &d), "awk '{print $2}'");
            assert_eq!(expand_inner("echo '$1' $1", &d), "echo '$1' 1");
            // Unknown names in foreign syntax are rewritten to host syntax.
            #[cfg(target_os = "windows")]
            assert_eq!(expand_inner("echo $HOME %PATH%", &d), "echo %USERPROFILE% %PATH%");
            #[cfg(not(target_os = "windows"))]
            assert_eq!(expand_inner("echo $HOME %PATH%", &d), "echo $HOME $PATH");
            assert_eq!(expand_inner("echo \\$1", &d), "echo \\$1");
        }

        #[test]
        fn transform_uses_expanded_inner() {
            let d = Parsed {
                lines: vec!["2".into(), "world".into()],
                words: vec!["2".into(), "world".into()],
            };
            // Portable `echo`: inner `$1` is piper's word 1, not the shell's.
            assert_eq!(
                substitute_arg_with_stdin("$1=(echo VAL-$1)", &d, b"2\nworld\n"),
                "VAL-2"
            );
            // The asking use case: sed script with a computed replacement.
            assert_eq!(
                substitute_arg_with_stdin("s/$1/\"$1=(echo VAL-$1)\"/g", &d, b"2\nworld\n"),
                "s/2/\"VAL-2\"/g"
            );
            // Quoted inner placeholders are left for the child shell:
            // `awk '{print $2}'` still sees awk's field 2.
            #[cfg(not(target_os = "windows"))]
            {
                let a = Parsed {
                    lines: vec!["hello hello".into()],
                    words: vec!["hello".into(), "hello".into()],
                };
                assert_eq!(
                    substitute_arg_with_stdin("$1=(awk '{print $2}')", &a, b"hello hello\n"),
                    "hello"
                );
            }
        }
}

