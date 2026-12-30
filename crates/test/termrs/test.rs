//! Consolidated unit tests for the `termrs` crate.
//! Generated from the per-module test files; each nested module keeps
//! the imports of the module it used to sit beside.

mod app_tests {
    #![allow(unused_imports)]
    use crate::app::*;
    use std::path::PathBuf;
    use ratatui::layout::Rect;
    use ratatui::style::{Modifier, Style};
    use ratatui::widgets::{Block, Borders};
    use ratatui_textarea::{Input, Key as TaKey, TextArea};
    use tachyonfx::EffectManager;
    use throbber_widgets_tui::ThrobberState;
    use tui_menu::{MenuEvent, MenuItem, MenuState};
    use crate::commands_db::{self, CommandDb, SavedCommand};
    use crate::config::{Config, FxKind, ThemeColors};
    use crate::font::FontEntry;
    use crate::image_view::ImageView;
    use crate::keys::{self, Key, KeyKind, KeyPress, Mods};
    use crate::layout::LayoutFile;
    use crate::pty::{ScreenFormat, ScreenSource};
    use crate::scrollback::ScrollbackView;
    use crate::workspace::{Direction, SplitDir, Workspace};

        fn key(key: Key, mods: Mods) -> KeyPress {
            KeyPress {
                key,
                mods,
                text: None,
                kind: KeyKind::Press,
            }
        }

        /// `--fast` boots one pane and leaves the saved layout alone.
        #[test]
        fn fast_boot_ignores_saved_layout() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let text = "[[workspaces]]\nname = \"a\"\ntree = \"Pane\"\n\
                        [[workspaces]]\nname = \"b\"\ntree = \"Pane\"\n";
            let mut config = Config::default();
            // The default layout path sits next to the config source.
            let dir = unique_temp_path("fast-dir");
            std::fs::create_dir_all(&dir).unwrap();
            config.source = Some(dir.join("config.toml"));
            std::fs::write(config.layout_path(), text).unwrap();

            let mut app = App::new_with_initial(
                config.clone(),
                None,
                rt.handle(),
                &wake,
                None,
                None,
                false,
                true,
                None,
            )
            .expect("app boots");
            assert_eq!(app.ws().name, "main");
            assert_eq!(app.ws().leaf_ids().len(), 1);
            app.save_layout().expect("save works");
            assert_eq!(std::fs::read_to_string(config.layout_path()).unwrap(), text);
            std::fs::remove_dir_all(&dir).unwrap();
        }

        /// Closing a pane keeps it in the tree with a Close transition queued,
        /// then removes it once the effect deadline passes.
        #[test]
        fn close_pane_plays_transition_then_removes() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("close");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            assert_eq!(app.ws().leaf_ids().len(), 1);

            // ctrl+s splits (default bindings), ctrl+w closes.
            app.handle_key(key(Key::Char('s'), Mods::CONTROL));
            assert_eq!(app.ws().leaf_ids().len(), 2);

            app.handle_key(key(Key::Char('w'), Mods::CONTROL));
            // Still present while the close transition plays.
            assert_eq!(app.ws().leaf_ids().len(), 2);
            assert!(!app.closing.is_empty());
            let pending = app.drain_fx();
            assert!(pending.iter().any(|p| p.kind == FxKind::Close));

            // After the deadline the leaf is gone; the layout is only persisted
            // on demand, never automatically.
            std::thread::sleep(std::time::Duration::from_millis(500));
            app.poll_panes();
            assert!(app.closing.is_empty());
            assert_eq!(app.ws().leaf_ids().len(), 1);
            assert!(!layout.is_file(), "layout must not be auto-saved");
            app.run_command(Command::SaveLayout);
            assert!(layout.is_file(), "Save layout command persists the layout");
            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// With fx disabled the pane is removed immediately.
        #[test]
        fn close_pane_instant_when_fx_disabled() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("close-off");
            let mut cfg = Config::default();
            cfg.fx.enabled = false;
            let mut app = App::new(
                cfg,
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            app.handle_key(key(Key::Char('s'), Mods::CONTROL));
            assert_eq!(app.ws().leaf_ids().len(), 2);
            app.handle_key(key(Key::Char('w'), Mods::CONTROL));
            assert!(app.closing.is_empty());
            assert_eq!(app.ws().leaf_ids().len(), 1);
            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// ctrl+shift+z maximizes the focused pane; focus keys restore the layout
        /// AND move in one press (directional focus uses tiled geometry);
        /// splitting clears zoom.
        #[test]
        fn zoom_pane_toggle_and_focus_moves() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("zoom-pane");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            // ctrl+shift+z is bound to ZoomPane by default.
            assert!(matches!(
                app.lookup_command(&key(Key::Char('Z'), Mods::CONTROL | Mods::SHIFT)),
                Some(Command::ZoomPane)
            ));
            // Single pane: zoom is a no-op.
            app.run_command(Command::ZoomPane);
            assert_eq!(app.ws().zoomed(), None);

            // Split (stacked: old on top, new focused below), then maximize the
            // focused pane via the real keypress.
            app.handle_key(key(Key::Char('s'), Mods::CONTROL));
            let ids = app.ws().leaf_ids();
            assert_eq!(ids.len(), 2);
            let (top, bottom) = (ids[0], ids[1]);
            assert_eq!(app.ws().focused, bottom);
            app.handle_key(key(Key::Char('Z'), Mods::CONTROL | Mods::SHIFT));
            assert_eq!(app.ws().zoomed(), Some(bottom));
            assert!(app.status.contains("maximized"));

            // Seed tiled geometry the way a drawn frame would (tests never draw).
            app.ws_mut().set_tiled_rects(&[
                (top, ratatui::layout::Rect::new(0, 0, 80, 20)),
                (bottom, ratatui::layout::Rect::new(0, 20, 80, 20)),
            ]);
            // A focus key restores AND moves in one press.
            app.run_command(Command::FocusUp);
            assert_eq!(app.ws().zoomed(), None);
            assert_eq!(app.ws().focused, top);
            assert!(app.status.contains("restored"));
            // Cycling also restores and moves (wraps to the other pane).
            app.run_command(Command::ZoomPane);
            assert_eq!(app.ws().zoomed(), Some(top));
            app.run_command(Command::FocusNext);
            assert_eq!(app.ws().zoomed(), None);
            assert_eq!(app.ws().focused, bottom);
            // Nothing that way: still restores, focus stays put.
            app.run_command(Command::ZoomPane);
            app.run_command(Command::FocusDown);
            assert_eq!(app.ws().zoomed(), None);
            assert_eq!(app.ws().focused, bottom);

            // Toggling twice restores as well.
            app.run_command(Command::ZoomPane);
            assert!(app.ws().zoomed().is_some());
            app.run_command(Command::ZoomPane);
            assert_eq!(app.ws().zoomed(), None);

            // Splitting while zoomed restores first so the new pane is visible.
            app.run_command(Command::ZoomPane);
            assert!(app.ws().zoomed().is_some());
            app.handle_key(key(Key::Char('s'), Mods::CONTROL));
            assert_eq!(app.ws().zoomed(), None);
            assert_eq!(app.ws().leaf_ids().len(), 3);

            // Closing the zoomed pane clears the zoom.
            let target = app.ws().focused;
            app.run_command(Command::ZoomPane);
            assert_eq!(app.ws().zoomed(), Some(target));
            app.ws_mut().remove_leaf(target);
            assert_eq!(app.ws().zoomed(), None);

            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// Splitting opens the new shell in the focused pane's directory; a
        /// deleted directory falls back to the process directory.
        #[test]
        fn split_inherits_focused_cwd() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("split-cwd");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            let dir = std::env::temp_dir().join(format!(
                "termrs-split-cwd-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();

            // Pretend the focused shell reported this directory.
            let fid = app.ws().focused;
            app.ws_mut()
                .pane_mut(fid)
                .expect("focused pane")
                .set_cwd_for_test(dir.clone());
            app.handle_key(key(Key::Char('s'), Mods::CONTROL));
            assert_eq!(app.ws().leaf_ids().len(), 2);
            let nid = app.ws().focused;
            assert_ne!(nid, fid);
            assert_eq!(
                app.ws().pane(nid).expect("new pane").cwd(),
                dir.as_path(),
                "split shell starts in the focused directory"
            );

            // Deleted directory: split still works, from the process directory.
            let gone = dir.join("gone-missing");
            app.ws_mut()
                .pane_mut(nid)
                .expect("new pane")
                .set_cwd_for_test(gone);
            app.handle_key(key(Key::Char('s'), Mods::CONTROL));
            assert_eq!(app.ws().leaf_ids().len(), 3);
            let nid2 = app.ws().focused;
            assert_eq!(
                app.ws().pane(nid2).expect("third pane").cwd(),
                std::env::current_dir().unwrap().as_path()
            );

            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// Helix-style text objects and g-motions.
        #[test]
        fn select_text_objects_and_goto() {
            let line = "let foo = bar(1, 2);".to_string();
            // miw: inside word under cursor.
            let mut sel = SelectMode::from_lines(vec![line.clone()], (0, 5));
            sel.select_object('w', true);
            assert_eq!(sel.selected_text(), "foo");
            // maw includes trailing spaces.
            let mut sel = SelectMode::from_lines(vec![line.clone()], (0, 5));
            sel.select_object('w', false);
            assert_eq!(sel.selected_text(), "foo");
            // mi( : inside parentheses.
            let mut sel = SelectMode::from_lines(vec![line.clone()], (0, 15));
            sel.select_object('(', true);
            assert_eq!(sel.selected_text(), "1, 2");
            // ma( : around parentheses.
            let mut sel = SelectMode::from_lines(vec![line.clone()], (0, 15));
            sel.select_object('(', false);
            assert_eq!(sel.selected_text(), "(1, 2)");
            // gl / gh / gg / ge.
            let mut sel = SelectMode::from_lines(vec![line.clone(); 3], (1, 4));
            assert!(sel.goto('l'));
            assert_eq!(sel.cursor(), (1, 19));
            assert!(sel.goto('h'));
            assert_eq!(sel.cursor(), (1, 0));
            assert!(sel.goto('g'));
            assert_eq!(sel.cursor(), (0, 0));
            assert!(sel.goto('e'));
            assert_eq!(sel.cursor(), (2, 0));
            assert!(!sel.goto('z'));
        }

        /// `;` swaps the selection ends; `gl` hits the last char; `f`/`F` find.
        #[test]
        fn select_swap_goto_and_find() {
            let line = "a,b,c   ".to_string();
            let mut sel = SelectMode::from_lines(vec![line], (0, 0));
            sel.anchor = Some((0, 2));
            sel.cur = (0, 4);
            sel.swap_ends();
            assert_eq!(sel.anchor, Some((0, 4)));
            assert_eq!(sel.cur, (0, 2));
            // gl lands on the last non-blank character, not the padded end.
            sel.goto('l');
            assert_eq!(sel.cur, (0, 4));
            // f forward to the next ','.
            sel.cur = (0, 0);
            sel.find_char(',', true);
            assert_eq!(sel.cur, (0, 1));
            // F backward from the end.
            sel.cur = (0, 4);
            sel.find_char(',', false);
            assert_eq!(sel.cur, (0, 3));
            // Missing target leaves the cursor put.
            sel.cur = (0, 1);
            sel.find_char('z', true);
            assert_eq!(sel.cur, (0, 1));
        }

        /// Helix word motions: `w`/`b`/`e` on words, `W`/`B`/`E` on WORDs,
        /// crossing line boundaries.
        #[test]
        fn select_helix_word_motions() {
            let lines = vec!["foo bar  ".to_string(), "  baz".to_string()];
            let mut sel = SelectMode::from_lines(lines.clone(), (0, 0));
            // w: next word start.
            sel.word_forward(false);
            assert_eq!(sel.cursor(), (0, 4));
            sel.word_forward(false);
            assert_eq!(sel.cursor(), (1, 2));
            // At the last word: stay.
            sel.word_forward(false);
            assert_eq!(sel.cursor(), (1, 4));
            // b: to the start of the same word, then previous (crosses lines).
            sel.word_backward(false);
            assert_eq!(sel.cursor(), (1, 2));
            sel.word_backward(false);
            assert_eq!(sel.cursor(), (0, 4));
            sel.word_backward(false);
            assert_eq!(sel.cursor(), (0, 0));
            // At the first cell: stay.
            sel.word_backward(false);
            assert_eq!(sel.cursor(), (0, 0));
            // e: next word end.
            sel.word_end(false);
            assert_eq!(sel.cursor(), (0, 2));
            sel.word_end(false);
            assert_eq!(sel.cursor(), (0, 6));
            // WORD motions skip punctuation runs: "foo,bar baz".
            let mut sel = SelectMode::from_lines(vec!["foo,bar baz".to_string()], (0, 0));
            sel.word_forward(true);
            assert_eq!(sel.cursor(), (0, 8));
            sel.cur = (0, 0);
            sel.word_end(true);
            assert_eq!(sel.cursor(), (0, 6));
            sel.word_backward(true);
            assert_eq!(sel.cursor(), (0, 0));
            // Lowercase stops at punctuation.
            let mut sel = SelectMode::from_lines(vec!["foo,bar baz".to_string()], (0, 0));
            sel.word_forward(false);
            assert_eq!(sel.cursor(), (0, 4));
        }

        /// Helix line selections: `x` (extend, then next line), `X` (bounds),
        /// `%` (whole grid), `;` (collapse onto cursor).
        #[test]
        fn select_helix_line_objects() {
            let lines = vec!["ab  ".to_string(), "cdef".to_string()];
            // x selects the cursor's line up to the last non-blank.
            let mut sel = SelectMode::from_lines(lines.clone(), (1, 1));
            sel.extend_line();
            assert_eq!(sel.anchor, Some((1, 0)));
            assert_eq!(sel.cursor(), (1, 3));
            assert_eq!(sel.selected_text(), "cdef");
            // x again on a full line extends through the next line's end.
            let mut sel = SelectMode::from_lines(lines.clone(), (0, 0));
            sel.extend_line();
            assert_eq!(sel.selected_text(), "ab");
            sel.cur = (0, 1);
            sel.extend_line();
            assert_eq!(sel.selected_text(), "ab\ncdef");
            // X extends to the line bounds.
            let mut sel = SelectMode::from_lines(lines.clone(), (1, 2));
            sel.extend_line_bounds();
            assert_eq!(sel.anchor, Some((1, 0)));
            assert_eq!(sel.cursor(), (1, 3));
            // % selects the whole grid.
            let mut sel = SelectMode::from_lines(lines.clone(), (1, 1));
            sel.select_all();
            assert_eq!(sel.anchor, Some((0, 0)));
            assert_eq!(sel.cursor(), (1, 3));
            // ; collapses onto the cursor (zero-width, still a range).
            sel.collapse();
            assert_eq!(sel.anchor, Some((1, 3)));
            assert_eq!(sel.range(), Some((1, 3, 1, 3)));
        }

        /// Helix `t`/`T` stop one cell short; `mm` jumps to the matching bracket.
        #[test]
        fn select_helix_till_and_match() {
            let mut sel = SelectMode::from_lines(vec!["abca".to_string()], (0, 0));
            sel.find_till('c', true);
            assert_eq!(sel.cursor(), (0, 1));
            // Adjacent target: stay put. No match ahead: stay put.
            sel.cur = (0, 0);
            sel.find_till('b', true);
            assert_eq!(sel.cursor(), (0, 0));
            sel.find_till('z', true);
            assert_eq!(sel.cursor(), (0, 0));
            sel.cur = (0, 3);
            sel.find_till('a', false);
            assert_eq!(sel.cursor(), (0, 1));
            // mm jumps between matching brackets, nesting-aware.
            let mut sel = SelectMode::from_lines(vec!["((a))".to_string()], (0, 0));
            sel.match_bracket();
            assert_eq!(sel.cursor(), (0, 4));
            sel.match_bracket();
            assert_eq!(sel.cursor(), (0, 0));
            let mut sel = SelectMode::from_lines(vec!["[x] (y)".to_string()], (0, 4));
            sel.match_bracket();
            assert_eq!(sel.cursor(), (0, 6));
            // Not on a bracket: stay put.
            let mut sel = SelectMode::from_lines(vec!["abc".to_string()], (0, 1));
            sel.match_bracket();
            assert_eq!(sel.cursor(), (0, 1));
        }

        /// Edit command quoting (paths with spaces work).
        #[test]
        fn edit_invocation_quotes_path() {
            let p = std::path::Path::new("C:\\a b\\config.toml");
            let cmd = edit_invocation("notepad", p);
            assert!(cmd.starts_with("notepad "), "cmd: {cmd}");
            assert!(cmd.contains("config.toml"), "cmd: {cmd}");
            // The path is quoted for the platform shell.
            assert!(
                cmd.contains("\"C:\\a b\\config.toml\"") || cmd.contains("'C:\\a b\\config.toml'"),
                "cmd: {cmd}"
            );
        }

        /// `cursor_cell` maps the focused pane's cursor into the inner (border-less)
        /// pane area, for the GPU bar/underline cursor.
        #[test]
        fn cursor_cell_uses_inner_pane_area() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("cursorcell");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            let fid = app.ws().focused;
            app.ws_mut()
                .set_rects(&[(fid, ratatui::layout::Rect::new(0, 0, 20, 10))]);
            let (inner, row, col) = app.cursor_cell().expect("cursor visible");
            assert_eq!(inner, ratatui::layout::Rect::new(1, 1, 18, 8));
            assert_eq!((row, col), (0, 0));
            // Default theme asks for a bar cursor.
            assert_eq!(
                app.theme_colors().cursor_shape,
                crate::config::CursorShape::Bar
            );

            for w in &mut app.workspaces {
                w.kill_all();
            }
            rt.shutdown_background();
            let _ = std::fs::remove_file(&layout);
        }

        /// While selecting, the GPU cursor hides: the selection overlay owns the
        /// cursor, so only the highlighted end shows.
        #[test]
        fn cursor_cell_hidden_while_selecting() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("cursorselect");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            let fid = app.ws().focused;
            app.ws_mut()
                .set_rects(&[(fid, ratatui::layout::Rect::new(0, 0, 20, 10))]);
            assert!(app.cursor_cell().is_some(), "cursor visible normally");
            app.toggle_select();
            assert!(app.select.is_some(), "select mode entered");
            assert!(
                app.cursor_cell().is_none(),
                "GPU cursor hidden while selecting"
            );
            app.toggle_select();
            assert!(app.cursor_cell().is_some(), "cursor back after leaving");

            for w in &mut app.workspaces {
                w.kill_all();
            }
            rt.shutdown_background();
            let _ = std::fs::remove_file(&layout);
        }

        /// Empty input completes from the shell's cwd; images rank first.
        #[test]
        fn completion_lists_directory_from_cwd() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("complete");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            let dir = std::env::temp_dir().join(format!("termrs-cwd-{}", std::process::id()));
            let _ = std::fs::create_dir_all(&dir);
            std::fs::write(dir.join("zed.png"), b"x").unwrap();
            std::fs::write(dir.join("alpha.txt"), b"x").unwrap();
            let fid = app.ws().focused;
            app.ws_mut()
                .pane_mut(fid)
                .expect("focused pane")
                .set_cwd_for_test(dir.clone());

            // Empty input -> completes an entry from the directory (image first).
            let ghost = app.complete_path("").expect("a completion");
            assert_eq!(ghost, "zed.png", "completes from empty input: {ghost:?}");
            // Typed prefix narrows it.
            assert_eq!(app.complete_path("al").expect("match"), "pha.txt");

            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// `exit` in the only pane quits the app instead of lingering.
        #[test]
        fn exit_in_last_pane_quits() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("exit");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            let fid = app.ws().focused;
            app.ws_mut()
                .pane_mut(fid)
                .expect("focused pane")
                .write(b"exit\r");
            let mut quit = false;
            for _ in 0..200 {
                app.poll_panes();
                if app.should_quit {
                    quit = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            assert!(quit, "app quits when its last shell exits");
            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// New workspaces reuse the smallest free `ws-N` number.
        #[test]
        fn workspace_index_reused_after_close() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("idx");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            app.new_workspace();
            app.new_workspace();
            assert_eq!(app.workspaces[1].name, "ws-1");
            assert_eq!(app.workspaces[2].name, "ws-2");
            // Close ws-1 (switch to it first), then create: ws-1 comes back.
            app.switch_to(1);
            app.close_current_workspace();
            assert_eq!(app.workspaces.len(), 2);
            app.new_workspace();
            assert_eq!(app.workspaces[2].name, "ws-1");
            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            // Detach without waiting for stuck PTY readers (see run_inner).
            rt.shutdown_background();
        }

        /// Cloning a workspace rebuilds the same split tree and each pane's
        /// directory under a fresh `ws-N`, and switches to it.
        #[test]
        fn clone_workspace_copies_layout_and_dirs() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("clone");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");

            // Split into two panes and give the focused one a distinctive cwd.
            let dir = std::env::temp_dir().join(format!(
                "termrs-clone-cwd-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            app.handle_key(key(Key::Char('s'), Mods::CONTROL));
            let source = app.ws().focused;
            app.ws_mut()
                .pane_mut(source)
                .expect("focused pane")
                .set_cwd_for_test(dir.clone());
            let src_ids = app.ws().leaf_ids();
            assert_eq!(src_ids.len(), 2);

            app.clone_current_workspace();
            assert_eq!(app.workspaces.len(), 2);
            assert_eq!(app.current, 1);
            assert_eq!(app.ws().name, "ws-1");
            // Same shape, fresh (distinct) pane ids.
            let clone_ids = app.ws().leaf_ids();
            assert_eq!(clone_ids.len(), src_ids.len());
            assert!(clone_ids.iter().all(|id| !src_ids.contains(id)));
            // The pane cloned from the source's focused leaf starts in its
            // directory (leaf order is visual order, the split's second leaf).
            let cloned_second = clone_ids[1];
            assert_eq!(
                app.ws().pane(cloned_second).expect("cloned pane").cwd(),
                dir.as_path()
            );

            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// Zoom keys queue a font-size request for the window host.
        #[test]
        fn zoom_queues_font_size_request() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("zoom");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            assert_eq!(app.font_size, 16);
            app.handle_key(key(Key::Char('+'), Mods::CONTROL));
            assert_eq!(app.take_zoom_request(), Some(17));
            assert_eq!(app.font_size, 17);
            app.handle_key(key(Key::Char('-'), Mods::CONTROL));
            assert_eq!(app.take_zoom_request(), Some(16));
            app.handle_key(key(Key::Char('0'), Mods::CONTROL));
            assert_eq!(app.take_zoom_request(), None);
            assert!(app.status.contains("16px"));
            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// The font picker filters fuzzily and always offers the system default
        /// first (pure logic, no panes needed).
        #[test]
        fn font_picker_filters_and_lists_default_first() {
            let entries = vec![
                FontEntry {
                    name: "Zeta".to_string(),
                    path: PathBuf::from("/fonts/Zeta.ttf"),
                    mono: Some(true),
                },
                FontEntry {
                    name: "alpha".to_string(),
                    path: PathBuf::from("/fonts/alpha.ttf"),
                    mono: Some(false),
                },
            ];
            let mut p = FontPicker::new(entries, "/fonts/Zeta.ttf", 18);
            assert_eq!(p.results.len(), 3);
            assert!(p.results[0].item.path.as_os_str().is_empty());
            assert_eq!(p.active, "/fonts/Zeta.ttf");
            assert_eq!(p.size, 18);
            assert_eq!(p.focus, PickerFocus::List);
            // The active font is preselected so its preview shows immediately.
            assert_eq!(p.results[p.selected].item.name, "Zeta");
            p.query = "alp".to_string();
            p.refilter();
            assert_eq!(p.results.len(), 1);
            assert_eq!(p.results[0].item.name, "alpha");
            // The probe flag survives filtering (drives the row warning tag).
            assert_eq!(p.results[0].mono, Some(false));
            p.query = "zzz-no-match".to_string();
            p.refilter();
            assert!(p.results.is_empty());
            p.query.clear();
            p.refilter();
            assert_eq!(p.results.len(), 3);
        }

        /// Visible-row probing fills unknown flags and the cache survives
        /// refilters; unparsable files stay untagged without panicking.
        #[test]
        fn font_probe_visible_fills_and_caches() {
            let dir = std::env::temp_dir().join(format!(
                "termrs-fontprobe-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let junk = dir.join("junk.ttf");
            std::fs::write(&junk, b"not a font").unwrap();
            let mut p = FontPicker::new(
                vec![FontEntry {
                    name: "junk".to_string(),
                    path: junk,
                    mono: None,
                }],
                "",
                16,
            );
            p.probe_visible(0, 10);
            assert!(p.results[1].mono.is_none(), "unparsable stays untagged");

            // A real installed font (when one exists) probes to Some and the
            // flag survives refiltering.
            if let Some(real) = crate::font::scan_fonts().into_iter().next() {
                let mut p = FontPicker::new(vec![real], "", 16);
                p.probe_visible(0, 10);
                assert!(p.results[1].mono.is_some());
                p.query = "zzz-no-match-ever".to_string();
                p.refilter();
                p.query.clear();
                p.refilter();
                assert!(p.results[1].mono.is_some(), "cached across refilters");
            }
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// Picking a font updates `[general] font` in memory and on disk and
        /// queues a live rebuild for the window host.
        #[test]
        fn font_pick_updates_config_and_queues_rebuild() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let dir = std::env::temp_dir().join(format!(
                "termrs-fontpick-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let cfg_path = dir.join("config.toml");
            std::fs::write(&cfg_path, "# comment\n[general]\nfont_size = 16\n").unwrap();
            let fake_font = dir.join("Fake.ttf");
            std::fs::write(&fake_font, b"not a real font, only readable").unwrap();
            let layout = dir.join("layout.toml");

            let cfg = Config::load(Some(cfg_path.as_path()));
            let mut app =
                App::new(cfg, Some(layout), rt.handle(), &wake, None, None, false).expect("app boots");
            let entry = FontEntry {
                name: "Fake".to_string(),
                path: fake_font.clone(),
                mono: None,
            };
            app.font_picker = Some(FontPicker::new(vec![entry], "", 16));
            // Move past the "system default" first row onto the fake font.
            app.handle_key(key(Key::Down, Mods::empty()));
            app.handle_key(key(Key::Enter, Mods::empty()));
            assert!(app.font_picker.is_none(), "picker closes on pick");
            let want = fake_font.to_string_lossy().into_owned();
            assert_eq!(app.config.general.font, want);
            assert_eq!(app.config.general.font_size, 16);
            assert_eq!(app.take_font_request(), Some(want.clone()));
            assert!(app.status.contains("Fake"), "status: {}", app.status);
            let on_disk = std::fs::read_to_string(&cfg_path).unwrap();
            assert!(on_disk.contains("# comment"), "comments survive: {on_disk}");
            let reloaded: Config = toml::from_str(&on_disk).unwrap();
            assert_eq!(reloaded.general.font, want);
            assert_eq!(reloaded.general.font_size, 16);

            // The default entry clears the field back to auto-detect.
            app.font_picker = Some(FontPicker::new(Vec::new(), &want, 16));
            app.handle_key(key(Key::Enter, Mods::empty()));
            assert_eq!(app.config.general.font, "");
            assert_eq!(app.take_font_request(), Some(String::new()));

            for w in &mut app.workspaces {
                w.kill_all();
            }
            rt.shutdown_background();
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// The preview worker answers off-thread: the latest request wins, stale
        /// results are dropped, repeats are not re-sent, and closing the picker
        /// drops the worker channels.
        #[test]
        fn font_preview_worker_delivers_latest_only() {
            let Some(real) = crate::font::scan_fonts().into_iter().next() else {
                return; // No installed fonts to render; nothing to prove.
            };
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("fontpreview");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            let entry = FontEntry {
                name: real.name.clone(),
                path: real.path.clone(),
                mono: None,
            };
            app.font_picker = Some(FontPicker::new(vec![entry], "", 24));
            // Past the "system default" row onto the real font.
            app.font_picker.as_mut().expect("picker").selected = 1;
            app.start_preview_worker();
            assert!(!app.font_preview_loading());

            // Two rapid requests (simulating fast up/down): only the second
            // generation may land on screen.
            app.request_font_preview();
            let gen1 = app.font_preview_gen;
            assert!(app.font_preview_loading());
            app.font_picker.as_mut().expect("picker").nudge_size(8);
            app.request_font_preview();
            assert_eq!(app.font_preview_gen, gen1 + 1);
            // Same (path, size) twice: no resend, no generation bump.
            app.request_font_preview();
            assert_eq!(app.font_preview_gen, gen1 + 1);

            // Poll until the latest render lands (stale ones are discarded).
            let want_size = app.font_picker.as_ref().expect("picker").size;
            let mut landed = false;
            for _ in 0..400 {
                app.poll_font_preview();
                if !app.font_preview_loading()
                    && let Some(((path, size), _, _)) = app.font_preview_meta()
                    && path == real.path.to_string_lossy()
                    && size == want_size
                {
                    landed = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            assert!(landed, "latest preview never landed");
            assert!(!app.font_preview_loading());

            // Closing the picker drops the worker channels.
            app.cancel_font_picker();
            assert!(app.font_preview_tx.is_none());
            assert!(app.font_preview_rx.is_none());
            assert!(!app.font_preview_loading());

            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// Tab focuses the size field; arrows/j/k and digits adjust the size
        /// live (queued as a zoom rebuild); Enter commits it to the config.
        #[test]
        fn font_picker_size_field_adjusts_and_commits() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let dir = std::env::temp_dir().join(format!(
                "termrs-fontsize-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let cfg_path = dir.join("config.toml");
            std::fs::write(&cfg_path, "[general]\nfont_size = 16\n").unwrap();
            let layout = dir.join("layout.toml");

            let cfg = Config::load(Some(cfg_path.as_path()));
            let mut app =
                App::new(cfg, Some(layout), rt.handle(), &wake, None, None, false).expect("app boots");
            app.open_font_picker();
            assert_eq!(app.config.general.font_size, 16);

            // Tab -> size field.
            app.handle_key(key(Key::Tab, Mods::empty()));
            assert_eq!(app.font_picker.as_ref().unwrap().focus, PickerFocus::Size);
            // Up / j step the size; each queues a live zoom rebuild.
            app.handle_key(key(Key::Up, Mods::empty()));
            assert_eq!(app.font_picker.as_ref().unwrap().size, 17);
            assert_eq!(app.take_zoom_request(), Some(17));
            app.handle_key(key(Key::Char('k'), Mods::empty()));
            assert_eq!(app.font_picker.as_ref().unwrap().size, 18);
            assert_eq!(app.take_zoom_request(), Some(18));
            app.handle_key(key(Key::Down, Mods::empty()));
            assert_eq!(app.font_picker.as_ref().unwrap().size, 17);
            app.handle_key(key(Key::Char('j'), Mods::empty()));
            assert_eq!(app.font_picker.as_ref().unwrap().size, 16);
            assert_eq!(app.take_zoom_request(), Some(16));
            // Typing digits sets an exact size.
            app.handle_key(key(Key::Char('2'), Mods::empty()));
            app.handle_key(key(Key::Char('4'), Mods::empty()));
            assert_eq!(app.font_picker.as_ref().unwrap().size, 24);
            assert_eq!(app.take_zoom_request(), Some(24));

            // Enter on the system-default row commits size (font stays auto).
            app.handle_key(key(Key::Enter, Mods::empty()));
            assert!(app.font_picker.is_none());
            assert_eq!(app.config.general.font, "");
            assert_eq!(app.config.general.font_size, 24);
            let reloaded: Config =
                toml::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
            assert_eq!(reloaded.general.font_size, 24);

            // Esc restores the entry state (font + size) without writing.
            let mut app = app;
            app.open_font_picker();
            app.handle_key(key(Key::Tab, Mods::empty()));
            app.handle_key(key(Key::Up, Mods::empty()));
            assert_eq!(app.font_size, 25);
            app.handle_key(key(Key::Esc, Mods::empty()));
            assert!(app.font_picker.is_none());
            assert_eq!(app.font_size, 24, "size restored on cancel");
            assert_eq!(app.take_zoom_request(), Some(24));

            for w in &mut app.workspaces {
                w.kill_all();
            }
            rt.shutdown_background();
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// A macro binding types its text (plus Enter) into the focused pane.
        #[test]
        fn macro_types_into_focused_pane() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("macro");
            let mut cfg = Config::default();
            cfg.macros.push(crate::config::Macro {
                keys: vec!["ctrl+m".to_string()],
                send: "macro_probe_xyz".to_string(),
                enter: false,
            });
            let mut app = App::new(
                cfg,
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            assert!(app.handle_key(key(Key::Char('m'), Mods::CONTROL)));
            let mut seen = false;
            for _ in 0..80 {
                app.poll_panes();
                let fid = app.ws().focused;
                if let Some(p) = app.ws().pane(fid)
                    && p.screen().contents().contains("macro_probe_xyz")
                {
                    seen = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            assert!(seen, "macro text reached the pane");
            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// POST /command text with doubled characters reaches the pane byte-
        /// intact. Regression test: per-character key events arrived as a
        /// microsecond burst of key-down records with no key-up in between,
        /// and ConPTY coalesced back-to-back identical key-downs (`a--b`
        /// arrived as `a-b`). Both the echoed line and the command output
        /// must contain the marker verbatim.
        #[test]
        fn http_command_preserves_doubled_chars() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("httpcmd");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            app.handle_http_command("echo probe--xx++yy");
            let mut seen = false;
            for _ in 0..80 {
                app.poll_panes();
                let fid = app.ws().focused;
                if let Some(p) = app.ws().pane(fid)
                    && p.screen().contents().contains("probe--xx++yy")
                {
                    seen = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            assert!(seen, "doubled chars survived /command injection");
            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// Selection text: whole grid without an anchor, sub-rect with one.
        #[test]
        fn select_mode_extracts_text() {
            let lines = vec![
                "hello world ".to_string(),
                "second line ".to_string(),
                "third       ".to_string(),
            ];
            let mut sel = SelectMode::from_lines(lines, (1, 0));
            assert_eq!(sel.selected_text(), "hello world\nsecond line\nthird");
            sel.anchor = Some((0, 0));
            sel.cur = (1, 5);
            assert_eq!(sel.selected_text(), "hello world\nsecond");
        }

        /// Movement and anchor toggling clamp to the grid.
        #[test]
        fn select_mode_moves_and_clamps() {
            let mut sel = SelectMode::from_lines(vec!["abc".to_string(); 3], (1, 1));
            sel.move_by(5, 5);
            assert_eq!(sel.cursor(), (2, 2));
            sel.move_by(-9, -9);
            assert_eq!(sel.cursor(), (0, 0));
            assert!(sel.range().is_none());
            sel.toggle_anchor();
            assert!(sel.range().is_some());
            sel.toggle_anchor();
            assert!(sel.range().is_none());
        }

        /// Snapshot refresh after a scroll carries the anchor with the content
        /// (and clamps a cursor/anchor that scrolled out of view).
        #[test]
        fn select_refresh_after_scroll_shifts_anchor() {
            let mut sel = SelectMode::from_lines(vec!["a".to_string(), "b".to_string()], (0, 0));
            sel.anchor = Some((0, 0));
            // Scrolled one line up into history: old content moved down one row.
            sel.refresh_after_scroll(vec!["H".to_string(), "a".to_string()], 1);
            assert_eq!(sel.cursor(), (0, 0));
            assert_eq!(sel.anchor, Some((1, 0)));
            // Scrolled back down to live: content moved back up.
            sel.refresh_after_scroll(vec!["a".to_string(), "b".to_string()], -1);
            assert_eq!(sel.anchor, Some((0, 0)));
            // Anchor at the edge that scrolls out of view clamps instead of
            // under/overflowing.
            sel.anchor = Some((1, 0));
            sel.refresh_after_scroll(vec!["H".to_string(), "a".to_string()], 1);
            assert_eq!(sel.anchor, Some((1, 0)));
        }

        /// In select mode, `k` on the top row scrolls back into history (and
        /// `j` on the bottom row scrolls forward), keeping the cursor on its
        /// edge row over the newly revealed line.
        #[test]
        fn select_edge_scrolls_pane_history() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("select-scroll");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            let fid = app.ws().focused;
            // More lines than fit on screen, so scrollback history exists.
            let mut fill = String::new();
            for i in 0..60 {
                fill.push_str(&format!("line{i:02}\r\n"));
            }
            app.ws_mut()
                .pane_mut(fid)
                .expect("pane")
                .feed_for_test(fill.as_bytes());
            app.toggle_select();
            assert!(app.select.is_some(), "select mode entered");
            // Jump to the top row (gg).
            app.handle_key(key(Key::Char('g'), Mods::empty()));
            app.handle_key(key(Key::Char('g'), Mods::empty()));
            assert_eq!(app.select.as_ref().unwrap().cursor().0, 0);
            let before = app.ws().pane(fid).expect("pane").screen().scrollback();
            assert_eq!(before, 0);
            // `k` at the top edge scrolls one line into history.
            app.handle_key(key(Key::Char('k'), Mods::empty()));
            let after = app.ws().pane(fid).expect("pane").screen().scrollback();
            assert_eq!(after, before + 1, "k at top scrolls back");
            assert!(app.select.is_some(), "still in select mode");
            assert_eq!(
                app.select.as_ref().unwrap().cursor().0,
                0,
                "cursor stays on the top row over new content"
            );
            // Jump to the bottom row (ge), then `j` scrolls back toward live.
            app.handle_key(key(Key::Char('g'), Mods::empty()));
            app.handle_key(key(Key::Char('e'), Mods::empty()));
            let rows = app.select.as_ref().unwrap().cursor().0 + 1;
            assert!(rows > 1);
            app.handle_key(key(Key::Char('j'), Mods::empty()));
            let back = app.ws().pane(fid).expect("pane").screen().scrollback();
            assert_eq!(back, after - 1, "j at bottom scrolls forward");
            assert!(app.select.is_some(), "still in select mode");
            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// ctrl+o opens the inbox: menu flag set and the dropdown group active.
        #[test]
        fn ctrl_o_opens_menu_dropdown() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("menu");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            assert!(!app.menu_open);
            app.handle_key(key(Key::Char('o'), Mods::CONTROL));
            assert!(app.menu_open, "ctrl+o opens the menu");
            assert!(app.menu.is_active(), "dropdown group is highlighted/opened");
            // Navigate and select a workspace entry: menu closes again.
            app.handle_key(key(Key::Enter, Mods::empty()));
            assert!(!app.menu_open);
            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// Opening the inbox highlights the current workspace's row (not always
        /// the first row), so Enter keeps you where you are.
        #[test]
        fn inbox_opens_on_current_workspace() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("menucur");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            app.new_workspace(); // ws-1
            app.new_workspace(); // ws-2, current
            assert_eq!(app.current, 2);
            app.handle_key(key(Key::Char('o'), Mods::CONTROL));
            assert!(app.menu_open);
            assert!(
                matches!(
                    app.menu.highlight().and_then(|i| i.data.clone()),
                    Some(WsAction::Switch(2))
                ),
                "highlight starts on the current workspace"
            );
            // Enter selects it: still on ws-2, menu closes.
            app.handle_key(key(Key::Enter, Mods::empty()));
            assert!(!app.menu_open);
            assert_eq!(app.current, 2);
            assert_eq!(app.ws().name, "ws-2");
            // Same when opening from the middle.
            app.switch_to(0);
            app.handle_key(key(Key::Char('o'), Mods::CONTROL));
            assert!(
                matches!(
                    app.menu.highlight().and_then(|i| i.data.clone()),
                    Some(WsAction::Switch(0))
                ),
                "highlight follows a switch"
            );
            app.handle_key(key(Key::Esc, Mods::empty()));
            assert!(!app.menu_open);
            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// The top menu is populated even before the inbox is opened, so the bar
        /// shows `[Workspaces]` from startup.
        #[test]
        fn menu_is_populated_without_opening() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("menubar");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            app.sync_menu();
            // Render the bar into a buffer and check the group labels appear.
            let area = ratatui::layout::Rect::new(0, 0, 60, 1);
            let mut buf = ratatui::buffer::Buffer::empty(area);
            ratatui::widgets::StatefulWidget::render(
                tui_menu::Menu::new(),
                area,
                &mut buf,
                app.menu_mut(),
            );
            let mut text = String::new();
            for x in 0..area.width {
                text.push_str(buf[(x, 0)].symbol());
            }
            assert!(
                text.contains("Workspaces") && text.contains("Actions") && text.contains("Commands"),
                "bar text: {text:?}"
            );
            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// The top-bar "Commands" menu opens the database picker and the save form.
        #[test]
        fn menu_commands_open_overlays() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("menucmd");
            let (cfg, dbpath) = config_with_temp_db("menucmd");
            let mut app = App::new(
                cfg,
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            app.open_inbox();
            assert!(app.menu_open, "inbox opened");

            app.apply_menu_action(WsAction::SavedCommands);
            assert!(
                app.command_picker_ref().is_some(),
                "picker opened from menu"
            );
            app.command_picker = None;

            app.apply_menu_action(WsAction::NewCommand);
            assert!(app.command_form_mut().is_some(), "form opened from menu");
            app.command_form = None;

            app.apply_menu_action(WsAction::ImportCheat);
            assert!(
                matches!(app.prompt().map(|p| p.kind), Some(PromptKind::CheatSheet)),
                "import opens the cheat.sh topic prompt"
            );

            for w in &mut app.workspaces {
                w.kill_all();
            }
            rt.shutdown_background();
            remove_db(&dbpath);
            let _ = std::fs::remove_file(&layout);
        }

        /// J/K (and shift+up/down) in the inbox reorder workspaces: the order
        /// changes, `current` follows its workspace, the menu stays open on the
        /// moved row, and the new order hits the layout file.
        #[test]
        fn inbox_move_reorders_workspaces() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("movews");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            app.new_workspace(); // ws-1
            app.new_workspace(); // ws-2
            let names = |a: &App| {
                a.workspaces
                    .iter()
                    .map(|w| w.name.clone())
                    .collect::<Vec<_>>()
            };
            assert_eq!(names(&app), ["main", "ws-1", "ws-2"]);
            app.switch_to(0);
            app.open_inbox();
            assert!(app.menu_open);

            // Row 0 (main) moves down with J; current follows it.
            app.handle_key(key(Key::Char('J'), Mods::empty()));
            assert!(app.menu_open, "menu stays open after a move");
            assert_eq!(names(&app), ["ws-1", "main", "ws-2"]);
            assert_eq!(app.current, 1);
            assert_eq!(app.workspaces[app.current].name, "main");
            assert!(
                matches!(
                    app.menu.highlight().and_then(|i| i.data.clone()),
                    Some(WsAction::Switch(1))
                ),
                "highlight follows the moved row"
            );
            // K moves it back up.
            app.handle_key(key(Key::Char('K'), Mods::empty()));
            assert_eq!(names(&app), ["main", "ws-1", "ws-2"]);
            assert_eq!(app.current, 0);
            // Clamp: K at the top is a no-op (menu still open, order kept).
            app.handle_key(key(Key::Char('K'), Mods::empty()));
            assert_eq!(names(&app), ["main", "ws-1", "ws-2"]);
            assert!(app.menu_open);
            // Shift+Down moves too.
            app.handle_key(key(Key::Down, Mods::SHIFT));
            assert_eq!(names(&app), ["ws-1", "main", "ws-2"]);
            // Moving another row across `current` keeps current on its workspace.
            app.handle_key(key(Key::Char('J'), Mods::empty()));
            assert_eq!(names(&app), ["ws-1", "ws-2", "main"]);
            assert_eq!(app.workspaces[app.current].name, "main");
            assert_eq!(app.current, 2);
            // Persistence is explicit: nothing is written until "Save layout".
            assert!(!layout.is_file(), "reorder must not auto-save");
            app.run_command(Command::SaveLayout);
            let text = std::fs::read_to_string(&layout).expect("layout saved");
            let file: crate::layout::LayoutFile = toml::from_str(&text).expect("layout parses");
            let saved: Vec<String> = file.workspaces.iter().map(|w| w.name.clone()).collect();
            assert_eq!(saved, ["ws-1", "ws-2", "main"]);

            // Plain j/k still navigate instead of moving.
            app.handle_key(key(Key::Char('j'), Mods::empty()));
            assert_eq!(names(&app), ["ws-1", "ws-2", "main"]);
            app.handle_key(key(Key::Esc, Mods::empty()));
            assert!(!app.menu_open);
            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// `move_workspace` tracks `current` through removals/insertions.
        #[test]
        fn move_workspace_keeps_current() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("movecur");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            app.new_workspace(); // ws-1
            app.new_workspace(); // ws-2
            app.new_workspace(); // ws-3 -> [main, ws-1, ws-2, ws-3]
            let names = |a: &App| {
                a.workspaces
                    .iter()
                    .map(|w| w.name.clone())
                    .collect::<Vec<_>>()
            };
            // Move first to last while current sits in the middle.
            app.switch_to(1); // ws-1
            app.move_workspace(0, 3);
            assert_eq!(names(&app), ["ws-1", "ws-2", "ws-3", "main"]);
            assert_eq!(app.workspaces[app.current].name, "ws-1");
            // Move last to first while current is last.
            app.switch_to(3); // main
            app.move_workspace(3, 0);
            assert_eq!(names(&app), ["main", "ws-1", "ws-2", "ws-3"]);
            assert_eq!(app.workspaces[app.current].name, "main");
            // No-ops and out-of-range moves change nothing.
            app.move_workspace(1, 1);
            app.move_workspace(0, 9);
            app.move_workspace(9, 0);
            assert_eq!(names(&app), ["main", "ws-1", "ws-2", "ws-3"]);
            assert_eq!(app.workspaces[app.current].name, "main");
            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// ctrl+p opens the palette and Enter runs the highlighted command.
        #[test]
        fn palette_runs_selected_command() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("palette");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            app.handle_key(key(Key::Char('p'), Mods::CONTROL));
            assert!(app.palette.is_some(), "ctrl+p opens the palette");
            // First entry is "Split horizontally".
            app.handle_key(key(Key::Enter, Mods::empty()));
            assert!(app.palette.is_none());
            assert_eq!(app.ws().leaf_ids().len(), 2, "command executed");
            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// The share QR modal owns keys and closes on esc/q.
        #[test]
        fn share_qr_modal_closes_on_escape() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("share-qr-modal");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            let qr = crate::share::ShareQr::new(1, "AB12", "https://example.test/#code=AB12")
                .expect("qr encodes");
            app.set_share_qr_for_test(qr);
            assert_eq!(app.mode(), Mode::ShareQr);
            app.handle_key(key(Key::Esc, Mods::empty()));
            assert_eq!(app.mode(), Mode::Normal);
            assert!(app.share_qr().is_none());
            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// The palette must offer the terminal-sharing commands (regression: they
        /// were added to `Command::ALL` and must be reachable via ctrl+p).
        #[test]
        fn palette_offers_share_commands() {
            let mut p = Palette::new();
            let labels: Vec<&str> = p.results.iter().map(|i| i.label).collect();
            assert!(
                labels.iter().any(|l| l.contains("Share terminal")),
                "palette missing Share terminal: {labels:?}"
            );
            assert!(
                labels.iter().any(|l| l.contains("Stop sharing")),
                "palette missing Stop sharing: {labels:?}"
            );
            assert!(
                labels.iter().any(|l| l.contains("Show share QR code")),
                "palette missing Show share QR code: {labels:?}"
            );
            // Fuzzy search for "share" finds it.
            for c in "share".chars() {
                p.push_char(c);
            }
            assert!(
                p.results.iter().any(|i| i.label.contains("Share terminal")),
                "typing 'share' does not match: {:?}",
                p.results.iter().map(|i| i.label).collect::<Vec<_>>()
            );
        }

        /// The help tree must show the key specs actually loaded from `[keys]`,
        /// not hardcoded defaults.
        #[test]
        fn help_rows_use_loaded_keybindings() {
            let keys = crate::config::Keys {
                split_vertical: vec!["ctrl+alt+v".to_string()],
                quit: vec!["ctrl+shift+q".to_string(), "alt+q".to_string()],
                ..crate::config::Keys::default()
            };
            let rows = help_rows(&keys);
            let find = |name: &str| {
                rows.iter().find_map(|row| match row {
                    HelpRow::Entry { action, keys } if *action == name => Some(keys.clone()),
                    _ => None,
                })
            };
            assert_eq!(find("Split vertically").as_deref(), Some("ctrl+alt+v"));
            assert_eq!(find("Quit").as_deref(), Some("ctrl+shift+q / alt+q"));
            assert!(
                rows.iter().any(|r| matches!(r, HelpRow::Section("Panes"))),
                "help tree must have category sections"
            );
        }

        /// Navigation keys scroll the help overlay; Esc closes it.
        #[test]
        fn help_overlay_scrolls_with_keys() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("help-scroll");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");

            app.run_command(Command::Help);
            assert!(app.about);
            assert_eq!(app.help_scroll, 0);

            app.handle_key(key(Key::Down, Mods::empty()));
            assert_eq!(app.help_scroll, 1, "down scrolls one line");
            app.handle_key(key(Key::PageDown, Mods::empty()));
            assert_eq!(app.help_scroll, 13, "page down scrolls twelve more");
            app.handle_key(key(Key::Home, Mods::empty()));
            assert_eq!(app.help_scroll, 0, "home returns to the top");
            app.handle_key(key(Key::End, Mods::empty()));
            assert_eq!(
                app.help_scroll,
                help_rows(&app.config.keys).len() as u16,
                "end jumps to the last row"
            );
            app.handle_key(key(Key::Esc, Mods::empty()));
            assert!(!app.about, "esc closes the help overlay");

            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// The palette must offer the MCP commands, including the action that
        /// stops the server on the focused pane.
        #[test]
        fn palette_offers_mcp_commands() {
            let p = Palette::new();
            let labels: Vec<&str> = p.results.iter().map(|i| i.label).collect();
            assert!(
                labels.iter().any(|l| l.contains("Open MCP")),
                "palette missing Open MCP: {labels:?}"
            );
            assert!(
                labels.iter().any(|l| l.contains("Stop MCP")),
                "palette missing Stop MCP: {labels:?}"
            );
        }

        /// Typing fuzzy-filters the palette; the query is editable.
        #[test]
        fn palette_fuzzy_filters_by_typing() {
            let mut p = Palette::new();
            let all = p.results.len();
            assert!(all > 5);
            for c in "spl".chars() {
                p.push_char(c);
            }
            assert_eq!(p.query, "spl");
            assert!(p.results.len() < all, "query narrows the list");
            // Contiguous matches rank first (fuzzy is a subsequence, so e.g.
            // "Focus pane left" also matches s..p..l).
            assert!(
                p.results[0].label.contains("Split") && p.results[1].label.contains("Split"),
                "best matches first: {:?}",
                p.results.iter().map(|i| i.label).collect::<Vec<_>>()
            );
            // Typing more is case-insensitive and non-contiguous (fuzzy).
            p.backspace();
            p.backspace();
            p.backspace();
            assert_eq!(p.query, "");
            assert_eq!(p.results.len(), all, "clearing restores everything");
            for c in "pt".chars() {
                p.push_char(c);
            }
            assert!(
                p.results.iter().any(|i| i.label.contains("Split")),
                "fuzzy subsequence matches Split"
            );
        }

        /// The palette's SELECTED command runs on Enter.
        #[test]
        fn palette_enter_runs_matched_command() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("palette-run");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            app.handle_key(key(Key::Char('p'), Mods::CONTROL));
            for c in "quit".chars() {
                app.handle_key(key(Key::Char(c), Mods::empty()));
            }
            app.handle_key(key(Key::Enter, Mods::empty()));
            assert!(app.should_quit, "typing 'quit' then enter quits");
            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// Running "Save layout" from the palette writes the file straight away.
        #[test]
        fn palette_save_layout_writes_immediately() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("palette-savelayout");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            assert!(!layout.is_file(), "nothing written before the command");
            app.handle_key(key(Key::Char('p'), Mods::CONTROL)); // command palette
            for c in "save layout".chars() {
                app.handle_key(key(Key::Char(c), Mods::empty()));
            }
            app.handle_key(key(Key::Enter, Mods::empty()));
            assert!(
                layout.is_file() && app.status.starts_with("layout saved"),
                "status: {}",
                app.status
            );
            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// Hot reload: valid edits apply; broken edits keep the old config and
        /// surface the parser's line/column in the status line.
        #[test]
        fn config_reload_applies_or_reports_error() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("reload");
            let cfg_path = unique_temp_path("cfg");
            std::fs::write(&cfg_path, "[general]\nscrollback = 1234\n").unwrap();
            let cfg = Config::load(Some(&cfg_path));
            let mut app = App::new(
                cfg,
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("boots");
            assert_eq!(app.config.general.scrollback, 1234);

            // Valid change applies.
            std::fs::write(&cfg_path, "[general]\nscrollback = 4321\n").unwrap();
            app.reload_config();
            assert_eq!(app.config.general.scrollback, 4321);
            assert!(app.status.contains("reloaded"));

            // Broken change is rejected; old value and an error are shown.
            std::fs::write(&cfg_path, "[general]\nscrollback = ???\n").unwrap();
            app.reload_config();
            assert_eq!(app.config.general.scrollback, 4321, "kept old config");
            assert!(
                app.status.contains("config error"),
                "status: {}",
                app.status
            );

            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            let _ = std::fs::remove_file(&cfg_path);
            rt.shutdown_background();
        }

        #[test]
        fn select_mode_enters_and_yanks() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("select");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");

            let mut mods = Mods::empty();
            mods.insert(Mods::CONTROL);
            mods.insert(Mods::SHIFT);
            app.handle_key(KeyPress {
                key: Key::Space,
                mods,
                text: None,
                kind: KeyKind::Press,
            });
            assert!(app.select.is_some(), "ctrl+shift+space enters select mode");

            // Home then End stay on the same row.
            app.handle_key(key(Key::Home, Mods::empty()));
            assert_eq!(app.select.as_ref().unwrap().cursor().1, 0);
            app.handle_key(key(Key::End, Mods::empty()));
            let row = app.select.as_ref().unwrap().cursor().0;
            assert_eq!(app.select.as_ref().unwrap().cursor().1, 79);
            app.handle_key(key(Key::Home, Mods::empty()));
            assert_eq!(app.select.as_ref().unwrap().cursor().0, row);

            // Anchor with v, move down, yank with y -> mode exits.
            app.handle_key(key(Key::Char('v'), Mods::empty()));
            assert!(app.select.as_ref().unwrap().range().is_some());
            app.handle_key(key(Key::Char('j'), Mods::empty()));
            app.handle_key(key(Key::Char('y'), Mods::empty()));
            assert!(app.select.is_none(), "y leaves select mode");
            assert!(app.status.starts_with("yanked") || app.status.contains("yank"));

            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// Mouse routing: ignored without tracking, forwarded with it, gated by
        /// modal state and the `[mouse]` switch.
        #[test]
        fn mouse_button_move_wheel_routing() {
            use crate::mouse::MouseButton as MButton;

            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("mouse");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            let fid = app.ws().focused;
            app.ws_mut()
                .set_rects(&[(fid, ratatui::layout::Rect::new(0, 0, 80, 24))]);
            // Fill scrollback so wheel scrolling has somewhere to go.
            let mut fill = String::new();
            for i in 0..30 {
                fill.push_str(&format!("line{i:02}\r\n"));
            }
            app.ws_mut()
                .pane_mut(fid)
                .expect("pane")
                .feed_for_test(fill.as_bytes());
            // Full-area (5,5) -> inner grid (4,4).
            let press = |app: &mut App| app.mouse_button(5, 5, MButton::Left, true, Mods::empty());

            // No tracking: clicks are ignored here (caller still focuses).
            assert_eq!(press(&mut app), MouseClickOutcome::Ignored);
            assert!(!app.mouse_move(5, 5, Mods::empty(), false));
            assert!(!app.mouse_move(5, 5, Mods::empty(), true));
            // Wheel without tracking scrolls back instead (returns false).
            assert!(!app.mouse_wheel(5, 5, 3, Mods::empty()));
            let sb = app.ws().pane(fid).expect("pane").screen().scrollback();
            assert_eq!(sb, 3);

            // App enables tracking: presses forward, releases too (1000 covers
            // both), motion stays off without 1003.
            app.ws_mut()
                .pane_mut(fid)
                .expect("pane")
                .feed_for_test(b"\x1b[?1000h\x1b[?1006h");
            assert_eq!(press(&mut app), MouseClickOutcome::Forwarded);
            assert_eq!(
                app.mouse_button(5, 5, MButton::Left, false, Mods::empty()),
                MouseClickOutcome::Forwarded
            );
            assert!(!app.mouse_move(5, 5, Mods::empty(), true));
            // Wheel is forwarded now (returns true); writing to the pane
            // jumps back to the live screen, clearing the 3 above.
            assert!(app.mouse_wheel(5, 5, 3, Mods::empty()));
            let sb2 = app.ws().pane(fid).expect("pane").screen().scrollback();
            assert_eq!(sb2, 0, "write() returns to the live screen");

            // Any-motion mode reports free moves as well.
            app.ws_mut()
                .pane_mut(fid)
                .expect("pane")
                .feed_for_test(b"\x1b[?1003h");
            assert!(app.mouse_move(5, 5, Mods::empty(), false));

            // An open menu consumes pane clicks (dismiss) instead of
            // forwarding them; the `[mouse] enabled = false` switch gates
            // everything else back to Ignored.
            app.menu_open = true;
            assert_eq!(press(&mut app), MouseClickOutcome::Menu);
            assert!(!app.menu_open, "pane click dismisses the menu");
            app.config.mouse.enabled = false;
            assert_eq!(press(&mut app), MouseClickOutcome::Ignored);
            assert!(!app.mouse_move(5, 5, Mods::empty(), false));
            app.config.mouse.enabled = true;

            // Modifier+click on empty space falls through (no link, no browser).
            let mut ctrl = Mods::empty();
            ctrl.insert(Mods::CONTROL);
            assert_eq!(
                app.mouse_button(5, 5, MButton::Left, true, ctrl),
                MouseClickOutcome::Forwarded
            );

            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// MCP clicks are pane-relative: they map onto the inner grid (border
        /// inset) and forward only when the pane's app tracks the mouse.
        #[test]
        fn mcp_mouse_click_translates_pane_coords() {
            use crate::mcp::McpReply;
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("mcpclick");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            let fid = app.ws().focused;
            app.ws_mut()
                .set_rects(&[(fid, ratatui::layout::Rect::new(0, 1, 80, 24))]);

            // Without tracking the click is rejected with a helpful message.
            match app.mcp_mouse_click(fid, 3, 2, crate::mouse::MouseButton::Left, None) {
                McpReply::Err(e) => assert!(e.contains("mouse tracking"), "err: {e}"),
                _ => panic!("expected rejection without tracking"),
            }

            // Out-of-grid coordinates are rejected before any hit-test.
            app.ws_mut()
                .pane_mut(fid)
                .expect("pane")
                .feed_for_test(b"\x1b[?1000h\x1b[?1002h\x1b[?1006h");
            match app.mcp_mouse_click(fid, 200, 2, crate::mouse::MouseButton::Left, None) {
                McpReply::Err(e) => assert!(e.contains("outside the pane grid"), "err: {e}"),
                _ => panic!("expected out-of-grid rejection"),
            }

            // In-bounds: press+release forwarded, reported by cell.
            match app.mcp_mouse_click(fid, 3, 2, crate::mouse::MouseButton::Left, None) {
                McpReply::Text(t) => assert!(t.contains("(3, 2)"), "text: {t}"),
                _ => panic!("expected a click report"),
            }

            // Drag with a non-left button: press, motion along the line, release.
            match app.mcp_mouse_drag(fid, (1, 1), (5, 4), crate::mouse::MouseButton::Right, None) {
                McpReply::Text(t) => assert!(t.contains("dragged Right"), "drag: {t}"),
                _ => panic!("expected a drag report"),
            }

            // An out-of-grid drag end is rejected before any bytes go out.
            match app.mcp_mouse_drag(fid, (1, 1), (200, 4), crate::mouse::MouseButton::Left, None) {
                McpReply::Err(e) => assert!(e.contains("outside the pane grid"), "err: {e}"),
                _ => panic!("expected out-of-grid drag rejection"),
            }

            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// Holding the button no longer streams identical motion reports: a
        /// repeat move in the same cell is coalesced, a new cell reports, and a
        /// fresh button gesture resets the cache.
        #[test]
        fn mouse_motion_is_coalesced_per_cell() {
            use crate::mouse::MouseButton as MButton;
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("mousecoalesce");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            let fid = app.ws().focused;
            app.ws_mut()
                .set_rects(&[(fid, ratatui::layout::Rect::new(0, 0, 80, 24))]);
            // Drag tracking (1002) + SGR.
            app.ws_mut()
                .pane_mut(fid)
                .expect("pane")
                .feed_for_test(b"\x1b[?1002h\x1b[?1006h");

            // First drag report at a cell is sent; an immediate repeat is not.
            assert!(
                app.mouse_move(5, 5, Mods::empty(), true),
                "first move reports"
            );
            assert!(
                !app.mouse_move(5, 5, Mods::empty(), true),
                "same cell is coalesced"
            );
            // A different cell reports again.
            assert!(
                app.mouse_move(6, 5, Mods::empty(), true),
                "new cell reports"
            );
            // Releasing and pressing again resets the cache, so the next move
            // at the very same cell reports.
            app.mouse_button(6, 5, MButton::Left, false, Mods::empty());
            app.mouse_button(6, 5, MButton::Left, true, Mods::empty());
            assert!(
                app.mouse_move(6, 5, Mods::empty(), true),
                "gesture reset re-reports"
            );

            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// `url_at` finds a fed link at inner-grid coords without opening
        /// anything (opening a real browser is never exercised in tests).
        #[test]
        fn mouse_url_at_finds_fed_link() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("mouseurl");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            let fid = app.ws().focused;
            app.ws_mut()
                .set_rects(&[(fid, ratatui::layout::Rect::new(0, 0, 80, 24))]);
            // Parser untouched by the live shell so far (no polls): home the
            // cursor and write one link row deterministically.
            app.ws_mut()
                .pane_mut(fid)
                .expect("pane")
                .feed_for_test(b"\x1b[Hhttps://example.com/x");
            // Full-area (1,1) is inner grid (0,0): the link starts there.
            assert_eq!(app.url_at(1, 1), Some("https://example.com/x".to_string()));
            assert_eq!(app.url_at(10, 1), Some("https://example.com/x".to_string()));
            assert_eq!(app.url_at(1, 5), None);
            // Default url_mod is ctrl; alt also parses via config.
            let mut alt = Mods::empty();
            alt.insert(Mods::ALT);
            assert_eq!(app.url_mods(), Mods::CONTROL);
            app.config.mouse.url_mod = "alt".to_string();
            assert_eq!(app.url_mods(), Mods::ALT);
            app.config.mouse.url_mod = "bogus".to_string();
            assert_eq!(app.url_mods(), Mods::CONTROL);

            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// The keymap routes config bindings to commands (single source of truth).
        #[test]
        fn keymap_routes_bindings_to_commands() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("keymap");
            let app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            let ctrl = |c: char| KeyPress {
                key: Key::Char(c),
                mods: Mods::CONTROL,
                text: None,
                kind: KeyKind::Press,
            };
            assert!(matches!(
                app.lookup_command(&ctrl('o')),
                Some(Command::Inbox)
            ));
            assert!(matches!(
                app.lookup_command(&ctrl('p')),
                Some(Command::CommandPalette)
            ));
            assert!(matches!(
                app.lookup_command(&ctrl('e')),
                Some(Command::EditConfig)
            ));
            assert!(matches!(
                app.lookup_command(&ctrl('y')),
                Some(Command::YankLast)
            ));
            // Unbound key -> no command (falls through to the terminal).
            assert!(app.lookup_command(&ctrl('z')).is_none());
            let mut app = app;
            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// The state pattern reports the right modal owner.
        #[test]
        fn mode_reflects_active_overlay() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("mode");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            assert_eq!(app.mode(), Mode::Normal);
            app.open_palette();
            assert_eq!(app.mode(), Mode::Palette);
            app.palette = None;
            app.prompt = Some(Prompt::open(PromptKind::AskAi));
            assert_eq!(app.mode(), Mode::Prompt);
            app.prompt = None;
            app.toggle_select();
            assert_eq!(app.mode(), Mode::Select);
            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// Window title reflects the focused pane and workspace.
        #[test]
        fn window_title_names_focus() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("title");
            let app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            let title = app.window_title();
            assert!(title.starts_with("termrs - "), "title: {title}");
            assert!(title.contains("main"), "title: {title}");
            let mut app = app;
            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// Config whose command database is a throwaway temp file.
        fn config_with_temp_db(tag: &str) -> (Config, std::path::PathBuf) {
            let db = unique_temp_path(tag).with_extension("db");
            let mut cfg = Config::default();
            cfg.commands.db = db.to_string_lossy().into_owned();
            (cfg, db)
        }

        fn remove_db(path: &std::path::Path) {
            let _ = std::fs::remove_file(path);
            let _ = std::fs::remove_file(path.with_extension("db-wal"));
            let _ = std::fs::remove_file(path.with_extension("db-shm"));
        }

        /// Type text into whichever overlay owns the keyboard.
        fn type_text(app: &mut App, text: &str) {
            for c in text.chars() {
                let k = if c == ' ' { Key::Space } else { Key::Char(c) };
                app.handle_key(key(k, Mods::empty()));
            }
        }

        /// Picking a saved command without placeholders types it and runs it.
        #[test]
        fn command_picker_runs_saved_command() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("cmdpick");
            let (cfg, dbpath) = config_with_temp_db("cmdpick");
            let mut app = App::new(
                cfg,
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            // The app opens it on first use only; these tests seed it first.
            app.db = Some(crate::commands_db::CommandDb::open(&dbpath).expect("db opens"));
            app.db
                .as_ref()
                .unwrap()
                .add("echo hi", "greet", "")
                .unwrap();

            app.handle_key(key(Key::Char('r'), Mods::CONTROL));
            assert!(app.command_picker_ref().is_some(), "ctrl+r opens picker");
            app.handle_key(key(Key::Enter, Mods::empty()));
            assert!(app.command_args.is_none());
            assert!(
                app.status.starts_with("run: echo hi"),
                "status: {}",
                app.status
            );
            assert_eq!(app.db.as_ref().unwrap().all().unwrap()[0].uses, 1);

            for w in &mut app.workspaces {
                w.kill_all();
            }
            rt.shutdown_background();
            remove_db(&dbpath);
            let _ = std::fs::remove_file(&layout);
        }

        /// A command with `{name}` placeholders opens a form and fills them in,
        /// quoting values that contain spaces.
        #[test]
        fn placeholder_command_prompts_then_fills() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("cmdargs");
            let (cfg, dbpath) = config_with_temp_db("cmdargs");
            let mut app = App::new(
                cfg,
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            // The app opens it on first use only; these tests seed it first.
            app.db = Some(crate::commands_db::CommandDb::open(&dbpath).expect("db opens"));
            app.db
                .as_ref()
                .unwrap()
                .add("cp {src} {dst}", "copy", "")
                .unwrap();
            app.open_commands();
            app.handle_key(key(Key::Enter, Mods::empty()));
            {
                let args = app.command_args.as_ref().expect("placeholder form");
                assert_eq!(args.names, vec!["src", "dst"]);
            }
            type_text(&mut app, "a b.txt");
            app.handle_key(key(Key::Tab, Mods::empty()));
            type_text(&mut app, "out");
            app.handle_key(key(Key::Enter, Mods::empty()));
            assert!(app.command_args.is_none());
            assert!(app.status.contains("\"a b.txt\""), "status: {}", app.status);
            assert!(app.status.starts_with("run: cp"), "status: {}", app.status);

            for w in &mut app.workspaces {
                w.kill_all();
            }
            rt.shutdown_background();
            remove_db(&dbpath);
            let _ = std::fs::remove_file(&layout);
        }

        /// The save form (ctrl+shift+r) persists command + comment.
        #[test]
        fn command_save_form_persists() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("cmdsave");
            let (cfg, dbpath) = config_with_temp_db("cmdsave");
            let mut app = App::new(
                cfg,
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");

            app.handle_key(key(Key::Char('r'), Mods::CONTROL | Mods::SHIFT));
            assert!(app.command_form_mut().is_some(), "ctrl+shift+r opens form");
            assert!(app.command_picker_ref().is_none(), "not the picker");
            type_text(&mut app, "git log --oneline -n {count}");
            app.handle_key(key(Key::Tab, Mods::empty()));
            type_text(&mut app, "recent commits");
            app.handle_key(key(Key::Enter, Mods::empty()));
            assert!(app.command_form_mut().is_none(), "form closed on save");

            let all = app.db.as_ref().unwrap().all().unwrap();
            assert_eq!(all.len(), 1);
            assert_eq!(all[0].command, "git log --oneline -n {count}");
            assert_eq!(all[0].comment, "recent commits");

            for w in &mut app.workspaces {
                w.kill_all();
            }
            rt.shutdown_background();
            remove_db(&dbpath);
            let _ = std::fs::remove_file(&layout);
        }

        /// Ctrl+e in the picker opens the edit table for the highlighted row;
        /// Enter updates it in place (tags and use counter kept) and Esc
        /// returns to the picker.
        #[test]
        fn command_picker_ctrl_e_edits_selected() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("cmdedit");
            let (cfg, dbpath) = config_with_temp_db("cmdedit");
            let mut app = App::new(
                cfg,
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            // The app opens it on first use only; these tests seed it first.
            app.db = Some(crate::commands_db::CommandDb::open(&dbpath).expect("db opens"));
            let id = app
                .db
                .as_ref()
                .unwrap()
                .add("git log", "recent commits", "git")
                .unwrap();
            app.db.as_ref().unwrap().mark_used(id).unwrap();

            // Esc from the edit table returns to the picker.
            app.handle_key(key(Key::Char('r'), Mods::CONTROL));
            assert!(app.command_picker_ref().is_some(), "picker opens");
            app.handle_key(key(Key::Char('e'), Mods::CONTROL));
            assert!(app.command_picker_ref().is_none(), "picker closed");
            let form = app.command_form_mut().expect("edit table opens");
            assert_eq!(form.edit_id, Some(id));
            assert_eq!(form.command_text(), "git log");
            assert_eq!(form.comment_text(), "recent commits");
            app.handle_key(key(Key::Esc, Mods::empty()));
            assert!(app.command_form_mut().is_none(), "form closed on esc");
            assert!(app.command_picker_ref().is_some(), "esc returns to picker");

            // Re-open, edit the command, Enter updates it in place.
            app.handle_key(key(Key::Char('e'), Mods::CONTROL));
            type_text(&mut app, " --oneline");
            app.handle_key(key(Key::Enter, Mods::empty()));
            assert!(app.command_form_mut().is_none(), "form closed on save");
            let row = &app.db.as_ref().unwrap().all().unwrap()[0];
            assert_eq!(row.command, "git log --oneline");
            assert_eq!(row.comment, "recent commits");
            assert_eq!(row.tags, "git", "tags kept");
            assert_eq!(row.uses, 1, "use counter kept");
            assert!(
                app.status.contains("updated command"),
                "status: {}",
                app.status
            );

            for w in &mut app.workspaces {
                w.kill_all();
            }
            rt.shutdown_background();
            remove_db(&dbpath);
            let _ = std::fs::remove_file(&layout);
        }

        /// Ctrl+e with a non-empty filter types `e` into the query instead of
        /// opening the edit table (fuzzy search keeps working).
        #[test]
        fn command_picker_plain_e_types_into_filter() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("cmdetype");
            let (cfg, dbpath) = config_with_temp_db("cmdetype");
            let mut app = App::new(
                cfg,
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            // The app opens it on first use only; these tests seed it first.
            app.db = Some(crate::commands_db::CommandDb::open(&dbpath).expect("db opens"));
            app.db
                .as_ref()
                .unwrap()
                .add("git log", "commits", "")
                .unwrap();

            app.handle_key(key(Key::Char('r'), Mods::CONTROL));
            type_text(&mut app, "e");
            assert!(app.command_picker_ref().is_some(), "picker stays open");
            assert!(app.command_form_mut().is_none(), "no edit table");
            assert_eq!(app.command_picker_ref().expect("picker").query, "e");

            for w in &mut app.workspaces {
                w.kill_all();
            }
            rt.shutdown_background();
            remove_db(&dbpath);
            let _ = std::fs::remove_file(&layout);
        }

        /// A finished cheat.sh import opens the tick-box picker with fresh rows
        /// unticked (dupes skipped); space ticks, Enter adds tagged rows.
        #[test]
        fn cheat_import_opens_picker_and_adds_ticked() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("cheatimport");
            let (cfg, dbpath) = config_with_temp_db("cheatimport");
            let mut app = App::new(
                cfg,
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            // The app opens it on first use only; these tests seed it first.
            app.db = Some(crate::commands_db::CommandDb::open(&dbpath).expect("db opens"));
            app.db
                .as_ref()
                .unwrap()
                .add("tar -czvf a.tgz dir", "old", "")
                .unwrap();
            let (tx, rx) = crossbeam_channel::bounded(1);
            tx.send(Ok(CheatImport {
                topic: "tar".into(),
                entries: vec![
                    crate::cheatsheet::CheatEntry {
                        command: "tar -xvf {archive}".into(),
                        comment: "extract".into(),
                    },
                    crate::cheatsheet::CheatEntry {
                        command: "tar -czvf a.tgz dir".into(),
                        comment: "create".into(),
                    },
                ],
            }))
            .unwrap();
            app.cheat_rx = Some(rx);
            app.poll_cheat();
            assert!(app.cheat_rx.is_none(), "channel consumed");
            assert_eq!(
                app.db.as_ref().unwrap().all().unwrap().len(),
                1,
                "nothing saved yet"
            );
            let picker = app.cheat_picker_ref().expect("review picker opens");
            assert_eq!(picker.results.len(), 1, "dupe filtered");
            assert_eq!(picker.checked_count(), 0, "starts unticked");
            assert!(
                app.status.contains("already saved"),
                "status: {}",
                app.status
            );

            // Empty Enter keeps it open; space ticks, Enter adds.
            app.handle_key(key(Key::Enter, Mods::empty()));
            assert!(
                app.cheat_picker_ref().is_some(),
                "empty submit keeps picker"
            );
            app.handle_key(key(Key::Space, Mods::empty()));
            assert_eq!(app.cheat_picker_ref().expect("picker").checked_count(), 1);
            app.handle_key(key(Key::Enter, Mods::empty()));
            assert!(app.cheat_picker_ref().is_none(), "submit closes picker");
            let all = app.db.as_ref().unwrap().all().unwrap();
            assert_eq!(all.len(), 2);
            assert!(
                all.iter().any(|c| c.tags == "cheat.sh:tar"),
                "tagged: {all:?}"
            );
            assert!(
                app.status.contains("added 1 commands"),
                "status: {}",
                app.status
            );
            assert!(
                app.command_picker_ref().is_some(),
                "command picker opens after"
            );

            for w in &mut app.workspaces {
                w.kill_all();
            }
            rt.shutdown_background();
            remove_db(&dbpath);
            let _ = std::fs::remove_file(&layout);
        }

        /// Ctrl+e in the import picker opens the edit table for the highlighted
        /// row; Enter rewrites the pending row (nothing saved), Esc returns.
        #[test]
        fn cheat_picker_ctrl_e_edits_row() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("cheatedit");
            let (cfg, dbpath) = config_with_temp_db("cheatedit");
            let mut app = App::new(
                cfg,
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            // The app opens it on first use only; these tests seed it first.
            app.db = Some(crate::commands_db::CommandDb::open(&dbpath).expect("db opens"));
            app.cheat_picker = Some(CheatPicker::new(
                "tar".into(),
                vec![
                    crate::cheatsheet::CheatEntry {
                        command: "tar -xvf {archive}".into(),
                        comment: "extract".into(),
                    },
                    crate::cheatsheet::CheatEntry {
                        command: "tar -tzvf {archive}".into(),
                        comment: "list".into(),
                    },
                ],
            ));

            // Ctrl+e on the first row opens the edit table.
            app.handle_key(key(Key::Char('e'), Mods::CONTROL));
            let form = app.command_form_mut().expect("edit table opens");
            assert_eq!(form.edit_cheat, Some(0));
            assert_eq!(form.origin, FormOrigin::CheatPicker);
            assert_eq!(form.command_text(), "tar -xvf {archive}");
            assert_eq!(form.comment_text(), "extract");

            // Modify command + comment (cursor starts at end), Enter rewrites
            // the pending row.
            type_text(&mut app, " extra");
            app.handle_key(key(Key::Tab, Mods::empty()));
            assert_eq!(app.command_form_mut().expect("form").field, 1);
            type_text(&mut app, " done");
            app.handle_key(key(Key::Enter, Mods::empty()));
            assert!(app.command_form_mut().is_none(), "form closed");
            let picker = app.cheat_picker_ref().expect("import picker still open");
            assert_eq!(picker.items[0].entry.command, "tar -xvf {archive} extra");
            assert_eq!(picker.items[0].entry.comment, "extract done");
            // Nothing reached the database.
            assert!(app.db.as_ref().unwrap().all().unwrap().is_empty());
            assert!(
                app.status.contains("edited import row"),
                "status: {}",
                app.status
            );

            // Esc from the edit table returns to the import picker.
            app.handle_key(key(Key::Char('e'), Mods::CONTROL));
            assert!(app.command_form_mut().is_some());
            app.handle_key(key(Key::Esc, Mods::empty()));
            assert!(app.command_form_mut().is_none());
            assert!(
                app.cheat_picker_ref().is_some(),
                "esc returns to import picker"
            );

            for w in &mut app.workspaces {
                w.kill_all();
            }
            rt.shutdown_background();
            remove_db(&dbpath);
            let _ = std::fs::remove_file(&layout);
        }

        /// Select-all / clear-all / Esc in the import review picker.
        #[test]
        fn cheat_picker_select_all_clear_and_cancel() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("cheatpick");
            let (cfg, dbpath) = config_with_temp_db("cheatpick");
            let mut app = App::new(
                cfg,
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            // The app opens it on first use only; these tests seed it first.
            app.db = Some(crate::commands_db::CommandDb::open(&dbpath).expect("db opens"));
            app.cheat_picker = Some(CheatPicker::new(
                "tar".into(),
                vec![
                    crate::cheatsheet::CheatEntry {
                        command: "tar -xvf {a}".into(),
                        comment: String::new(),
                    },
                    crate::cheatsheet::CheatEntry {
                        command: "tar -tzvf {a}".into(),
                        comment: String::new(),
                    },
                ],
            ));
            app.handle_key(key(Key::Char('a'), Mods::CONTROL));
            assert_eq!(app.cheat_picker_ref().expect("picker").checked_count(), 2);
            app.handle_key(key(Key::Char('u'), Mods::CONTROL));
            assert_eq!(app.cheat_picker_ref().expect("picker").checked_count(), 0);
            app.handle_key(key(Key::Esc, Mods::empty()));
            assert!(app.cheat_picker_ref().is_none());
            assert!(app.db.as_ref().unwrap().all().unwrap().is_empty());
            assert!(app.status.contains("cancelled"), "status: {}", app.status);

            for w in &mut app.workspaces {
                w.kill_all();
            }
            rt.shutdown_background();
            remove_db(&dbpath);
            let _ = std::fs::remove_file(&layout);
        }

        /// Unique temp layout path per test invocation, so a panicking run can
        /// never pollute the next one with a stale file.
        fn unique_temp_path(tag: &str) -> std::path::PathBuf {
            use std::time::{SystemTime, UNIX_EPOCH};
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            std::env::temp_dir().join(format!(
                "termrs-test-{tag}-{}-{nanos}.toml",
                std::process::id()
            ))
        }

        /// A pane-scoped MCP server driving the real App: open a server on the
        /// focused pane, then call a tool over HTTP while the UI thread answers
        /// pane queries (which only happens inside `poll_panes`).
        #[test]
        fn mcp_pane_serves_real_pane_queries() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("mcp");
            let mut cfg = Config::default();
            cfg.general.mcp_port = 0; // ephemeral: no clash with a real server
            let mut app = App::new(
                cfg,
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");

            app.open_mcp_pane(None);
            let pane_id = app.ws().focused;
            let port = app
                .mcp_servers
                .get(&pane_id)
                .expect("MCP server attached")
                .port;

            // Type a unique marker so the screen query must read real pane state.
            app.ws_mut()
                .pane_mut(pane_id)
                .expect("pane")
                .write(b"echo mcp-probe-123\r");
            let mut seen = false;
            for _ in 0..80 {
                app.poll_panes();
                let hit = app
                    .ws()
                    .pane(pane_id)
                    .map(|p| p.screen().contents().contains("mcp-probe-123"))
                    .unwrap_or(false);
                if hit {
                    seen = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            assert!(seen, "shell produced the probe line");

            // Drive MCP on a worker thread; the UI thread must keep polling to
            // answer the tool's pane query.
            let (done_tx, done_rx) = std::sync::mpsc::channel::<String>();
            std::thread::spawn(move || {
                let url = format!("http://127.0.0.1:{port}/mcp");
                let post = |body: &str, session: Option<&str>| -> (String, Option<String>) {
                    let mut req = ureq::post(&url)
                        .set("Content-Type", "application/json")
                        .set("Accept", "application/json, text/event-stream")
                        .set("MCP-Protocol-Version", "2025-11-25");
                    if let Some(s) = session {
                        req = req.set("Mcp-Session-Id", s);
                    }
                    let resp = req.send_string(body).expect("response");
                    let sid = resp.header("mcp-session-id").map(str::to_string);
                    (resp.into_string().unwrap_or_default(), sid)
                };
                let init = serde_json::json!({
                    "jsonrpc": "2.0", "id": 1, "method": "initialize",
                    "params": {
                        "protocolVersion": "2025-11-25", "capabilities": {},
                        "clientInfo": { "name": "test", "version": "0" }
                    }
                })
                .to_string();
                let (_, session) = post(&init, None);
                let session = session.expect("session id");
                let ready = serde_json::json!({
                    "jsonrpc": "2.0", "method": "notifications/initialized"
                })
                .to_string();
                let _ = post(&ready, Some(&session));
                let call = serde_json::json!({
                    "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                    "params": { "name": "termrs_get_screen", "arguments": {} }
                })
                .to_string();
                let (out, _) = post(&call, Some(&session));
                let _ = done_tx.send(out);
            });

            let mut screen = None;
            for _ in 0..400 {
                app.poll_panes();
                if let Ok(v) = done_rx.try_recv() {
                    screen = Some(v);
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            let screen = screen.expect("MCP get_screen completed");
            assert!(
                screen.contains("mcp-probe-123"),
                "MCP screen did not contain the probe: {screen}"
            );

            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// Opening MCP in the current pane must target the current workspace's
        /// focused pane, not the first workspace's same-numbered pane (pane ids
        /// used to collide as `0` in every workspace).
        #[test]
        fn mcp_open_here_targets_current_workspace() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("mcp-ws");
            let mut cfg = Config::default();
            cfg.general.mcp_port = 0;
            let mut app = App::new(
                cfg,
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            app.new_workspace();
            assert_eq!(app.workspaces.len(), 2);
            // Every live pane id must be unique across workspaces.
            let mut all: Vec<usize> = app
                .workspaces
                .iter()
                .flat_map(|w| w.leaf_ids())
                .collect();
            all.sort_unstable();
            all.dedup();
            assert_eq!(
                all.len(),
                app.workspaces.iter().map(|w| w.leaf_ids().len()).sum::<usize>(),
                "pane ids collide across workspaces: {:?}",
                app.workspaces
                    .iter()
                    .map(|w| w.leaf_ids())
                    .collect::<Vec<_>>()
            );

            // Open MCP in the current (second) workspace's focused pane.
            let current = app.current;
            let focused = app.ws().focused;
            assert!(
                app.workspaces[current].leaf_ids().contains(&focused),
                "focused pane must belong to current workspace"
            );
            app.open_mcp_pane(None);
            assert!(
                app.mcp_servers.contains_key(&focused),
                "MCP server must be keyed by the current pane"
            );
            // The server's pane must resolve to the current workspace, and the
            // status line must land on that pane (not workspace 0's pane).
            let pane = app.find_pane(focused).expect("pane resolves");
            let ws_idx = app
                .workspaces
                .iter()
                .position(|w| w.pane(focused).is_some())
                .expect("workspace resolves");
            assert_eq!(ws_idx, current, "MCP pane resolved to wrong workspace");
            assert!(
                pane.mcp_status.is_some(),
                "MCP status must be set on the current pane"
            );
            assert!(
                app.workspaces[0].pane(focused).is_none() || current == 0,
                "first workspace must not own the MCP pane"
            );

            // Stopping targets the focused pane and clears its status.
            app.run_command(Command::StopMcp);
            assert!(
                !app.mcp_servers.contains_key(&focused),
                "stop must remove the pane's server"
            );
            assert!(
                app.find_pane(focused)
                    .expect("pane resolves")
                    .mcp_status
                    .is_none(),
                "stop must clear the pane's MCP status"
            );
            // Stopping again is a harmless no-op.
            app.run_command(Command::StopMcp);
            assert!(!app.mcp_servers.contains_key(&focused));

            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

        /// Reading the open image's pixels for upload must not consume them:
        /// after a font-size change recreates the GPU backend, the overlay
        /// re-uploads from the same app state and used to come out blank.
        #[test]
        fn open_image_pixels_survive_repeated_uploads() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let layout = unique_temp_path("img");
            let mut app = App::new(
                Config::default(),
                Some(layout.clone()),
                rt.handle(),
                &wake,
                None,
                None,
                false,
            )
            .expect("app boots");
            app.set_image_for_test(ImageView {
                path: "test.png".into(),
                dims: (2, 2),
                rgba: vec![7u8; 2 * 2 * 4],
            });

            let first = app.image_rgba().expect("pixels");
            let second = app.image_rgba().expect("pixels after a rebuild");
            assert_eq!(first, second, "second upload got different pixels");
            assert_eq!(second.len(), 16);
            assert!(app.image_ref().is_some_and(|i| i.path == "test.png"));

            for w in &mut app.workspaces {
                w.kill_all();
            }
            let _ = std::fs::remove_file(&layout);
            rt.shutdown_background();
        }

}

mod cheatsheet_tests {
    #![allow(unused_imports)]
    use crate::cheatsheet::*;
    use std::collections::HashSet;
    use std::time::Duration;

        /// Real `cheat.sh/tar?T` shape (trimmed): markers, frontmatter,
        /// multi-line comments, stacked commands sharing one comment.
        const TAR_SAMPLE: &str = "#[cheat.sheets:tar]\n\
             # tar\n\
             # GNU version of the tar archiving utility\n\
             \n\
             # Delete file 'xdm' from the archive given to the `-f` flag.\n\
             tar --delete -f xdm_edited.tar.gz xdm\n\
             \n\
             # Extract the contents to the destination given to `-C`;\n\
             # falls back to the CWD when missing.\n\
             tar -C /mnt -xvf Tarball.tar\n\
             #[cheat:tar]\n\
             ---\n\
             tags: [ compression ]\n\
             ---\n\
             # To extract a .tgz or .tar.gz archive:\n\
             tar -xzvf /path/to/foo.tgz\n\
             tar -xzvf /path/to/foo.tar.gz\n\
             \n\
             # To create one:\n\
             $ tar -czvf /path/to/foo.tgz /path/to/foo/\n";

        #[test]
        fn parses_sections_comments_and_stacked_commands() {
            let got = parse_sheet(TAR_SAMPLE);
            assert_eq!(got.len(), 5, "entries: {got:?}");
            assert_eq!(got[0].command, "tar --delete -f xdm_edited.tar.gz xdm");
            assert!(got[0].comment.contains("Delete file"), "comment: {:?}", got[0].comment);
            // Multi-line comment block joins with a space.
            assert!(got[1].comment.contains("falls back"), "comment: {:?}", got[1].comment);
            // Markers, separators and frontmatter never become rows.
            assert!(!got.iter().any(|e| e.command.contains("cheat") || e.command == "---"));
            assert!(!got.iter().any(|e| e.comment.contains("cheat.sheets")));
            // Stacked commands share their comment block...
            assert_eq!(got[2].command, "tar -xzvf /path/to/foo.tgz");
            assert_eq!(got[3].command, "tar -xzvf /path/to/foo.tar.gz");
            assert_eq!(got[2].comment, got[3].comment);
            assert!(got[2].comment.contains("extract a .tgz"), "comment: {:?}", got[2].comment);
            // ...and a `$ ` prompt prefix is stripped.
            assert_eq!(got[4].command, "tar -czvf /path/to/foo.tgz /path/to/foo/");
        }

        /// Multi-source answer (`cheat:fd` + `tldr:fd` sections): headers are
        /// skipped, every other non-comment line is a command.
        #[test]
        fn parses_multisource_fd_sheet() {
            let sample = "cheat:fd\n\
                 # Simple search:\n\
                 fd <search query>\n\
                 \n\
                 # Specifying the root directory for the search:\n\
                 fd <search query> <directory>\n\
                 \n\
                 # Searching for a particular file extension:\n\
                 fd -e <file extension> <search query>\n\
                 \n\
                 tldr:fd\n\
                 # fd\n\
                 # An alternative to `find`.\n\
                 # Aims to be faster and easier to use than `find`.\n\
                 # More information: <https://github.com/sharkdp/fd>.\n\
                 \n\
                 # Recursively find files matching a specific pattern in the current directory:\n\
                 fd \"string|regex\"\n\
                 \n\
                 # Execute a command on each search result returned:\n\
                 fd \"string|regex\" --exec command\n";
            let got = parse_sheet(sample);
            assert_eq!(got.len(), 5, "entries: {got:?}");
            // Section headers never become rows...
            assert!(!got.iter().any(|e| e.command == "cheat:fd" || e.command == "tldr:fd"));
            // ...and every other line is picked up with its comment.
            assert_eq!(got[0].command, "fd {search_query}");
            assert!(got[0].comment.contains("Simple search"), "comment: {:?}", got[0].comment);
            assert_eq!(got[1].command, "fd {search_query} {directory}");
            assert_eq!(got[2].command, "fd -e {file_extension} {search_query}");
            assert_eq!(got[3].command, "fd \"string|regex\"");
            assert!(got[3].comment.contains("Recursively find"), "comment: {:?}", got[3].comment);
            assert_eq!(got[4].command, "fd \"string|regex\" --exec command");
        }

        #[test]
        fn section_headers_detected() {
            assert!(is_section_header("cheat:fd"));
            assert!(is_section_header("tldr:fd"));
            assert!(is_section_header("cheat:git/log"));
            assert!(is_section_header("section:"));
            assert!(!is_section_header("fd <search query>"));
            assert!(!is_section_header("C:\\path\\file:"));
            assert!(!is_section_header("http://host:8080"));
            assert!(!is_section_header("tags: [ x ]"));
            assert!(!is_section_header(":"));
            assert!(!is_section_header("not a header: with spaces"));
        }

        #[test]
        fn html_bodies_rejected() {
            assert!(is_html_body("<html>\n<head><title>cheat.sh/fd</title>"));
            assert!(is_html_body("<!DOCTYPE html><html lang=\"en\">"));
            assert!(is_html_body("  \n<HTML>"));
            assert!(!is_html_body("# tar\ntar -xvf foo.tar\n"));
            assert!(!is_html_body("cheat:fd\n# hi\nfd x\n"));
        }

        #[test]
        fn blanks_do_not_reset_comments() {
            // Every `#` line above a command is its comment, blanks or not.
            let got = parse_sheet("# what it does\n\ncmd --flag\n");
            assert_eq!(got.len(), 1);
            assert_eq!(got[0].comment, "what it does", "got: {got:?}");
            // ...including multi-line blocks split by blanks, and inheritance
            // past a blank after a consumed block.
            let got = parse_sheet("# line one\n\n# line two\ncmd-a\n\ncmd-b\n");
            assert_eq!(got.len(), 2);
            assert_eq!(got[0].comment, "line one line two", "got: {got:?}");
            assert_eq!(got[1].comment, "line one line two", "got: {got:?}");
        }

        #[test]
        fn placeholders_become_picker_values() {
            assert_eq!(cheats_to_placeholders("tar -xvf <archive>"), "tar -xvf {archive}");
            assert_eq!(
                cheats_to_placeholders("cp <source file> <dest>"),
                "cp {source_file} {dest}"
            );
            assert_eq!(
                cheats_to_placeholders("tar -czvf <target.tar> <dir>"),
                "tar -czvf {target_tar} {dir}"
            );
            // Shell syntax stays literal: redirect-from, heredoc, bare `<`.
            assert_eq!(cheats_to_placeholders("cmd <- file"), "cmd <- file");
            assert_eq!(cheats_to_placeholders("cat <<EOF"), "cat <<EOF");
            assert_eq!(cheats_to_placeholders("a<b"), "a<b");
            assert_eq!(cheats_to_placeholders("echo <>"), "echo <>");
            assert_eq!(cheats_to_placeholders("plain command"), "plain command");
        }

        #[test]
        fn topics_encode_safely() {
            assert_eq!(encode_topic("tar"), "tar");
            assert_eq!(encode_topic("git/log"), "git/log");
            assert_eq!(encode_topic("c++"), "c++");
            assert_eq!(encode_topic("a b"), "a%20b");
            assert_eq!(encode_topic("a?b"), "a%3Fb");
        }

        #[test]
        fn dedupe_skips_saved_commands() {
            let entries = vec![
                CheatEntry { command: "tar -xvf {f}".into(), comment: String::new() },
                CheatEntry { command: "tar -czvf a b".into(), comment: String::new() },
            ];
            let existing: HashSet<String> = ["tar -czvf a b".to_string()].into_iter().collect();
            let fresh = dedupe_new(entries, &existing);
            assert_eq!(fresh.len(), 1);
            assert_eq!(fresh[0].command, "tar -xvf {f}");
        }

        /// A remote server cannot make us buffer more than the cap.
        #[test]
        fn response_body_is_capped() {
            let big = vec![b'x'; 2048];
            let err = read_capped(std::io::Cursor::new(big), 1024).expect_err("over cap");
            assert!(err.contains("larger than"), "err: {err}");
            let ok = read_capped(std::io::Cursor::new(b"# tar\n"), 1024).expect("small body");
            assert_eq!(ok, "# tar\n");
            // Exactly at the cap is fine (the cap is a maximum, not exclusive).
            let at = vec![b'y'; 1024];
            assert_eq!(read_capped(std::io::Cursor::new(at), 1024).expect("at cap").len(), 1024);
            // Invalid UTF-8 is reported, not lossily imported.
            assert!(read_capped(std::io::Cursor::new(vec![0xff, 0xfe]), 1024).is_err());
        }

        /// Live fetch (needs network): run explicitly, never in the suite.
        /// Proves text mode (HTML bodies are rejected) and multi-source parse.
        #[test]
        #[ignore = "needs network; run with --ignored"]
        fn live_fetch_tar_sheet() {
            let text = fetch_topic("tar").expect("cheat.sh reachable");
            let entries = parse_sheet(&text);
            assert!(!entries.is_empty(), "tar sheet parsed to nothing");
            assert!(
                entries.iter().any(|e| e.command.contains("tar")),
                "no tar command found"
            );
            // Multi-source topic: text (not HTML), only runnable rows.
            let fd = fetch_topic("fd").expect("cheat.sh fd reachable");
            let entries = parse_sheet(&fd);
            assert!(!entries.is_empty(), "fd sheet parsed to nothing");
            assert!(
                entries.iter().all(|e| e.command.contains("fd")),
                "non-fd rows imported: {entries:?}"
            );
            assert!(
                !entries.iter().any(|e| e.command.contains("cheat:") || e.command.contains("tldr:")),
                "section headers imported: {entries:?}"
            );
        }

}

mod commands_db_tests {
    #![allow(unused_imports)]
    use crate::commands_db::*;
    use std::path::{Path, PathBuf};
    use rusqlite::Connection;

        fn temp_db(tag: &str) -> PathBuf {
            let mut p = std::env::temp_dir();
            p.push(format!(
                "termrs-db-{tag}-{}-{}.db",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            p
        }

        #[test]
        fn add_query_delete_roundtrip() {
            let path = temp_db("roundtrip");
            let db = CommandDb::open(&path).expect("open");
            let id = db.add("git status", "show the working tree", "git").unwrap();
            assert!(id > 0);
            let all = db.all().unwrap();
            assert_eq!(all.len(), 1);
            assert_eq!(all[0].command, "git status");
            assert_eq!(all[0].comment, "show the working tree");
            assert_eq!(all[0].uses, 0);

            db.mark_used(id).unwrap();
            assert_eq!(db.all().unwrap()[0].uses, 1);

            db.delete(id).unwrap();
            assert!(db.all().unwrap().is_empty());
            let _ = std::fs::remove_file(&path);
        }

        #[test]
        fn placeholders_are_unique_and_ordered() {
            assert_eq!(placeholders("cp {src} {dst} {src}"), vec!["src", "dst"]);
            assert_eq!(placeholders("echo {missing_brace"), Vec::<String>::new());
            assert_eq!(placeholders("echo {a b}"), Vec::<String>::new());
            assert_eq!(placeholders("no placeholders here"), Vec::<String>::new());
        }

        #[test]
        fn fill_quotes_only_when_needed() {
            let v = vec![("file".to_string(), "a b.txt".to_string())];
            assert_eq!(fill("rm {file}", &v), "rm \"a b.txt\"");
            assert_eq!(fill("rm \"{file}\"", &v), "rm \"a b.txt\"");
            let one = vec![("file".to_string(), "notes.txt".to_string())];
            assert_eq!(fill("cat {file}", &one), "cat notes.txt");
        }
}

mod config_tests {
    #![allow(unused_imports)]
    use crate::config::*;
    use std::path::PathBuf;
    use serde::{Deserialize, Serialize};

        #[test]
        fn defaults_parse() {
            let cfg: Config = toml::from_str(&Config::default_toml()).unwrap();
            assert_eq!(cfg.general.scrollback, 2000);
            assert_eq!(cfg.keys.quit, vec!["ctrl+q".to_string()]);
            assert_eq!(cfg.window.opacity, 1.0);
            assert!(cfg.window.decorations);
            assert!(cfg.window.background_image.is_empty());
            assert!(cfg.fx.enabled);
            assert_eq!(cfg.fx.resolve(FxKind::Fresh), Some(("metalheart".into(), 450)));
            assert_eq!(cfg.fx.resolve(FxKind::Close), Some(("dissolve".into(), 350)));
            assert_eq!(cfg.fx.resolve(FxKind::Focus), Some(("flash".into(), 300)));
            assert_eq!(cfg.fx.resolve(FxKind::Workspace), Some(("metalheart".into(), 350)));
            assert_eq!(cfg.ai.timeout_s, 60);
            assert_eq!(cfg.keys.pane_zoom, vec!["ctrl+shift+z".to_string()]);
            assert!(cfg.mouse.enabled);
            assert_eq!(cfg.mouse.url_mod, "ctrl");
        }

        /// A custom `[mouse]` section parses; unknown url mods are tolerated
        /// here (the app falls back to ctrl when interpreting them).
        #[test]
        fn mouse_section_parses() {
            let cfg: Config = toml::from_str("[mouse]\nenabled = false\nurl_mod = \"alt\"\n").unwrap();
            assert!(!cfg.mouse.enabled);
            assert_eq!(cfg.mouse.url_mod, "alt");
            // Absent section keeps defaults.
            let cfg: Config = toml::from_str("[keys]\nquit = \"alt+q\"\n").unwrap();
            assert!(cfg.mouse.enabled);
            assert_eq!(cfg.mouse.url_mod, "ctrl");
        }

        #[test]
        fn share_section_parses() {
            let cfg: Config = toml::from_str(
                "[share]\npage_url = \"https://example.com/termrs\"\nallow_control = false\ncode_len = 10\n",
            )
            .unwrap();
            assert_eq!(cfg.share.page_url, "https://example.com/termrs");
            assert!(!cfg.share.allow_control);
            assert_eq!(cfg.share.code_len, 10);
            // Absent section keeps defaults.
            let cfg: Config = toml::from_str("[keys]\nquit = \"alt+q\"\n").unwrap();
            assert_eq!(cfg.share.page_url, "https://Owlyat.github.io/Termrs/");
            assert!(cfg.share.allow_control);
            assert_eq!(cfg.share.code_len, 6);
            // A `[share]` section without page_url also gets the default URL.
            let cfg: Config = toml::from_str("[share]\nallow_control = true\n").unwrap();
            assert_eq!(cfg.share.page_url, "https://Owlyat.github.io/Termrs/");
        }

        /// The `.config` home is the canonical config location and the first
        /// search candidate; bootstrapping writes parseable defaults there.
        #[test]
        fn config_home_is_dotconfig_first() {
            let home = Config::home_dir().expect("home dir known");
            assert!(
                home.ends_with(".config/termrs") || home.ends_with(".config\\termrs"),
                "home: {}",
                home.display()
            );
            let def = Config::default_path().expect("default path known");
            assert_eq!(def, home.join("config.toml"));
            let cands = Config::candidates();
            assert_eq!(cands.first(), Some(&def), "candidates: {cands:?}");

            // Bootstrap into an isolated temp dir (never the real home).
            let dir = std::env::temp_dir().join(format!(
                "termrs-cfg-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let path = dir.join("termrs").join("config.toml");
            let written = Config::bootstrap_default_at(&path).expect("bootstrap");
            assert_eq!(written, path);
            let text = std::fs::read_to_string(&path).unwrap();
            let cfg: Config = toml::from_str(&text).expect("bootstrapped config parses");
            assert_eq!(cfg.ai.timeout_s, 60);
            // Second call keeps the existing file (does not overwrite edits).
            std::fs::write(&path, "[general]\nscrollback = 1234\n").unwrap();
            assert_eq!(Config::bootstrap_default_at(&path), Some(path.clone()));
            assert!(std::fs::read_to_string(&path).unwrap().contains("1234"));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn keys_accept_string_or_list() {
            let single: Config = toml::from_str("[keys]\nquit = \"alt+q\"\n").unwrap();
            assert_eq!(single.keys.quit, vec!["alt+q".to_string()]);
            let multi: Config =
                toml::from_str("[keys]\nquit = [\"ctrl+q\", \"alt+q\"]\n").unwrap();
            assert_eq!(
                multi.keys.quit,
                vec!["ctrl+q".to_string(), "alt+q".to_string()]
            );
        }

        #[test]
        fn startup_parses_with_defaults_and_appends_to_default_config() {
            let text = format!(
                "{}\n[[startup]]\ncommand = \"ls\"\n",
                Config::default_toml()
            );
            let cfg = Config::parse_with_source(&text, None).expect("parse");
            assert_eq!(cfg.startup.len(), 1);
            assert_eq!(cfg.startup[0].workspace, "");
            assert_eq!(cfg.startup[0].pane, 1);
            assert_eq!(cfg.startup[0].command, "ls");
            assert!(cfg.startup[0].enter);
        }

        #[test]
        fn theme_and_macros_parse() {
            let cfg: Config = toml::from_str(
                "[theme]\nforeground = \"#6d7655\"\nbackground = \"#1f1f1f\"\ncursor = \"#c3cea0\"\naccent = \"#c3cea0\"\n\
                 [[macros]]\nkeys = [\"ctrl+B\"]\nsend = \"wsl w3m\"\nenter = true\n",
            )
            .unwrap();
            let colors = cfg.theme.resolve();
            assert_eq!(colors.fg, [0x6d, 0x76, 0x55]);
            assert_eq!(colors.bg, [0x1f, 0x1f, 0x1f]);
            assert_eq!(colors.cursor, Some([0xc3, 0xce, 0xa0]));
            assert_eq!(colors.accent, Some([0xc3, 0xce, 0xa0]));
            assert_eq!(colors.cursor_shape, CursorShape::Bar);
            assert_eq!(cfg.macros.len(), 1);
            assert_eq!(cfg.macros[0].keys, vec!["ctrl+B".to_string()]);
            assert_eq!(cfg.macros[0].send, "wsl w3m");
            assert!(cfg.macros[0].enter);
        }

        #[test]
        fn cursor_shape_parses() {
            for (text, want) in [
                ("bar", CursorShape::Bar),
                ("underline", CursorShape::Underline),
                ("block", CursorShape::Block),
                ("weird", CursorShape::Bar),
            ] {
                let cfg: Config = toml::from_str(&format!("[theme]\ncursor_shape = \"{text}\"\n")).unwrap();
                assert_eq!(cfg.theme.resolve().cursor_shape, want, "shape {text}");
            }
        }

        #[test]
        fn theme_bad_hex_falls_back() {
            let cfg: Config = toml::from_str("[theme]\nforeground = \"nope\"\n").unwrap();
            let colors = cfg.theme.resolve();
            assert_eq!(colors.fg, [0xdc, 0xdc, 0xdc]);
            assert_eq!(colors.cursor, None);
        }

        #[test]
        fn fx_resolve_honours_switch_and_values() {
            let off = FxConfig {
                enabled: false,
                ..FxConfig::default()
            };
            assert_eq!(off.resolve(FxKind::Fresh), None);
            let unknown = FxConfig {
                open: "spin".into(),
                ..FxConfig::default()
            };
            assert_eq!(unknown.resolve(FxKind::Fresh), None);
            let zero = FxConfig {
                close_ms: 0,
                ..FxConfig::default()
            };
            assert_eq!(zero.resolve(FxKind::Close), None);
            let big = FxConfig {
                focus_ms: 99999,
                ..FxConfig::default()
            };
            assert_eq!(big.resolve(FxKind::Focus), Some(("flash".into(), 2000)));
        }

        #[test]
        fn window_section_parses_and_clamps() {
            let cfg: Config =
                toml::from_str("[window]\nbackground_image = \"bg.png\"\nopacity = 0.4\ndecorations = false\n")
                    .unwrap();
            assert_eq!(cfg.window.background_image, "bg.png");
            assert_eq!(cfg.window.clamped_opacity(), 0.4);
            assert!(!cfg.window.decorations);
            let odd = Window {
                opacity: 9.0,
                ..Window::default()
            };
            assert_eq!(odd.clamped_opacity(), 1.0);
        }

        #[test]
        fn partial_file_keeps_defaults() {
            let cfg: Config = toml::from_str("[keys]\nquit = \"alt+q\"\n").unwrap();
            assert_eq!(cfg.keys.quit, vec!["alt+q".to_string()]);
            assert_eq!(cfg.keys.split_vertical, vec!["ctrl+v".to_string()]);
        }

        /// Configs compare by value: the window host uses this to notice
        /// hot-reloaded `[window]` edits (backdrop, decorations, transparency).
        #[test]
        fn config_equality_detects_edits() {
            let a = Config::default();
            assert_eq!(a, a.clone());
            let mut b = Config::default();
            b.window.background_image = "bg.png".into();
            assert_ne!(a, b);
            b.window.background_image.clear();
            assert_eq!(a, b);
            b.window.transparent = !b.window.transparent;
            assert_ne!(a, b);
        }

        /// The `[general]` key writer replaces in place, inserts after the
        /// header, or appends a section -- comments and siblings survive.
        #[test]
        fn set_general_key_edits_surgically() {
            // Replace existing, keep comments and other keys.
            let text = "# top\n[general]\n# keep me\nfont = \"old.ttf\"\nscrollback = 5\n[keys]\nquit = \"q\"\n";
            let out = set_general_key(text, "font", "\"new.ttf\"");
            assert!(out.contains("font = \"new.ttf\""), "out: {out}");
            assert!(!out.contains("old.ttf"), "out: {out}");
            assert!(out.contains("# keep me") && out.contains("scrollback = 5"));
            assert!(out.contains("[keys]"));
            // `fontx` is not `font`; commented lines are ignored.
            let tricky = "[general]\n# font = \"x\"\nfontx = 1\n";
            let out = set_general_key(tricky, "font", "\"n\"");
            assert!(out.contains("# font = \"x\"") && out.contains("fontx = 1"));
            assert!(out.contains("\nfont = \"n\""), "out: {out}");
            // Insert after the header when missing.
            let missing = "[general]\nscrollback = 5\n";
            assert_eq!(
                set_general_key(missing, "font", "\"n\""),
                "[general]\nfont = \"n\"\nscrollback = 5\n"
            );
            // Append a section when there is none; trailing newline preserved.
            assert_eq!(
                set_general_key("[keys]\nquit = \"q\"\n", "font", "\"n\""),
                "[keys]\nquit = \"q\"\n\n[general]\nfont = \"n\"\n"
            );
            assert_eq!(set_general_key("", "font", "\"n\""), "[general]\nfont = \"n\"");
        }

        /// `write_font_settings` round-trips through a real file: font + size
        /// written, file still parses, other content intact.
        #[test]
        fn write_font_settings_roundtrip() {
            let dir = std::env::temp_dir().join(format!(
                "termrs-cfgfont-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("config.toml");
            std::fs::write(&path, "# comment\n[general]\nfont_size = 18\n").unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            let mut cfg = Config::parse_with_source(&text, Some(path.clone())).unwrap();
            cfg.general.font = "C:\\Fonts\\My Font.ttf".to_string();
            cfg.general.font_size = 30;
            assert_eq!(cfg.write_font_settings().unwrap(), path);
            let back = std::fs::read_to_string(&path).unwrap();
            assert!(back.contains("# comment"), "comment kept: {back}");
            let reloaded: Config = toml::from_str(&back).unwrap();
            assert_eq!(reloaded.general.font, "C:\\Fonts\\My Font.ttf");
            assert_eq!(reloaded.general.font_size, 30);
            // An existing font_size line is replaced, not duplicated.
            assert_eq!(back.matches("font_size =").count(), 1, "back: {back}");
            let _ = std::fs::remove_dir_all(&dir);
        }

        fn scratch_dir(tag: &str) -> std::path::PathBuf {
            let dir = std::env::temp_dir().join(format!(
                "termrs-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        /// A `[general] # comment` header is still the general table: the old
        /// exact-match missed it and appended a *second* `[general]`, which made
        /// the file fail to parse on the next load.
        #[test]
        fn set_general_key_sees_header_with_comment() {
            let text = "[general] # main settings\nfont_size = 14\n";
            let out = set_general_key(text, "font_size", "20");
            assert_eq!(out, "[general] # main settings\nfont_size = 20\n");
            assert_eq!(out.matches("[general]").count(), 1);
            toml::from_str::<Config>(&out).expect("still valid toml");
            // `[[general]]`-like and other tables are not it.
            assert!(!is_general_header("[generalx]"));
            assert!(!is_general_header("[[general]]"));
            assert!(is_general_header("[ general ]"));
        }

        /// Absurd sizes from a hand-edited file are clamped, not honoured.
        #[test]
        fn out_of_range_values_are_clamped() {
            let cfg = Config::parse_with_source("[general]\nfont_size = 5000\nscrollback = 99999999\n", None).unwrap();
            assert_eq!(cfg.general.font_size, MAX_FONT_SIZE);
            assert_eq!(cfg.general.scrollback, MAX_SCROLLBACK);
            let cfg = Config::parse_with_source("[general]\nfont_size = 1\nscrollback = 0\n", None).unwrap();
            assert_eq!(cfg.general.font_size, MIN_FONT_SIZE);
            assert_eq!(cfg.general.scrollback, 2000);
        }

        /// Writes replace the file whole and leave no temp file behind.
        #[test]
        fn write_atomic_replaces_without_leftovers() {
            let dir = scratch_dir("atomic");
            let path = dir.join("layout.toml");
            write_atomic(&path, "first").unwrap();
            write_atomic(&path, "second").unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
            let names: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(names, vec!["layout.toml".to_string()], "temp file left behind");
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// First-run bootstrap writes defaults but never clobbers an existing file.
        #[test]
        fn bootstrap_never_overwrites_existing_config() {
            let dir = scratch_dir("boot");
            let path = dir.join("sub").join("config.toml");
            assert_eq!(Config::bootstrap_default_at(&path), Some(path.clone()));
            assert!(std::fs::read_to_string(&path).unwrap().contains("[general]"));
            std::fs::write(&path, "# mine\n").unwrap();
            assert_eq!(Config::bootstrap_default_at(&path), Some(path.clone()));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "# mine\n");
            let _ = std::fs::remove_dir_all(&dir);
        }
}

mod env_tests {
    #![allow(unused_imports)]
    use crate::app::*;
    use crate::config::Config;
    use crate::envcfg::*;
    use crate::keys::*;
    use ratatui::layout::Rect;
    use ratatui_textarea::TextArea;
    use std::collections::BTreeMap;

    fn kp(key: Key) -> KeyPress {
        KeyPress { key, mods: Mods::empty(), text: None, kind: KeyKind::Press }
    }

    fn typ(ed: &mut EnvEditor, s: &str) {
        for c in s.chars() {
            ed.handle_key(&kp(Key::Char(c)));
        }
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("termrs-env-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn key_value_validation_and_overlay() {
        assert!(valid_key("FOO") && valid_key("_A1"));
        for bad in ["", "1BAD", "with space", "A-B", "é"] {
            assert!(!valid_key(bad), "accepted key {bad:?}");
        }
        assert!(valid_value("") && valid_value("a=b \"q\" \\ $HOME;"));
        for bad in ["a\nb", "a\rb", "a\0b"] {
            assert!(!valid_value(bad), "accepted value {bad:?}");
        }
        let mut ov = EnvOverlay::default();
        ov.unset.insert("FOO".into());
        ov.set_var("FOO", "bar");
        assert!(!ov.unset.contains("FOO"));
        assert_eq!(ov.set.get("FOO").map(String::as_str), Some("bar"));
        let mut both = EnvOverlay::default();
        both.unset.insert("A".into());
        both.set.insert("A".into(), "new".into());
        both.set.insert("B".into(), "b".into());
        let mut calls = Vec::new();
        both.apply_with(|k, v| calls.push((k.to_string(), v.map(str::to_string))));
        assert_eq!(calls, vec![("A".into(), None), ("A".into(), Some("new".into())), ("B".into(), Some("b".into()))]);
        let mut k = EnvOverlay::default(); k.set_var("1BAD", "x");
        assert!(matches!(k.validate(), Err(EnvError::InvalidKey(k)) if k == "1BAD"));
        let mut v = EnvOverlay::default(); v.set_var("FOO", "a\nb");
        assert!(matches!(v.validate(), Err(EnvError::InvalidValue(k)) if k == "FOO"));
        let mut u = EnvOverlay::default(); u.unset.insert("with space".into());
        assert!(matches!(u.validate(), Err(EnvError::InvalidKey(k)) if k == "with space"));
    }

    #[test]
    fn overlay_load_save_roundtrip_and_errors() {
        let dir = temp_dir("io");
        let path = dir.join("env.toml");
        let mut ov = EnvOverlay::default();
        ov.set_var("EMPTY", "");
        ov.set_var("SPECIAL", "a=b \"q\" \\ path; $HOME");
        ov.unset.insert("GONE".into());
        ov.save(&path).expect("save");
        assert_eq!(EnvOverlay::load(&path).expect("load"), ov);
        let mut overlap = EnvOverlay::default();
        overlap.unset.insert("BOTH".into());
        overlap.set.insert("BOTH".into(), "v".into());
        let overlap_path = dir.join("overlap.toml");
        overlap.save(&overlap_path).expect("save overlap");
        let loaded = EnvOverlay::load(&overlap_path).expect("load overlap");
        assert!(loaded.unset.is_empty(), "load must normalize overlap");
        assert_eq!(loaded.set.get("BOTH").map(String::as_str), Some("v"));
        assert_eq!(EnvOverlay::load(&dir.join("missing.toml")).unwrap(), EnvOverlay::default());
        let bad_path = dir.join("bad.toml");
        std::fs::write(&bad_path, "not valid = [\n").unwrap();
        assert!(matches!(EnvOverlay::load(&bad_path), Err(EnvError::Toml(_))));
        std::fs::write(&bad_path, "[set]\n\"1BAD\" = \"x\"\n").unwrap();
        assert!(matches!(EnvOverlay::load(&bad_path), Err(EnvError::InvalidKey(_))));
        std::fs::write(&bad_path, "[set]\nFOO = \"a\\nb\"\n").unwrap();
        assert!(matches!(EnvOverlay::load(&bad_path), Err(EnvError::InvalidValue(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_rows_merges_sorts_and_ignores_orphan_unset() {
        let base = BTreeMap::from([("A".into(), "1".into()), ("B".into(), "2".into())]);
        let mut ov = EnvOverlay::default();
        ov.set_var("A", "9");
        ov.set_var("C", "new");
        ov.unset.insert("B".into());
        ov.unset.insert("ORPHAN".into());
        let rows = build_rows(&base, &ov);
        let summary: Vec<_> = rows.iter().map(|r| (r.name.as_str(), r.value.as_str(), r.kind)).collect();
        assert_eq!(summary, vec![("A", "9", EnvRowKind::Overridden), ("B", "2", EnvRowKind::Unset), ("C", "new", EnvRowKind::New)]);
    }

    #[test]
    fn editor_new_row_flow_and_bad_names() {
        let mut ed = EnvEditor::open(BTreeMap::new(), EnvOverlay::default());
        assert!(!ed.is_insert() && ed.handle_key(&kp(Key::Char('n'))) == EnvEditorAction::None);
        assert!(ed.is_insert() && matches!(ed.insert.as_ref().unwrap().kind, InsertKind::NewName));
        typ(&mut ed, "FOO");
        assert_eq!(ed.handle_key(&kp(Key::Enter)), EnvEditorAction::None);
        assert!(matches!(ed.insert.as_ref().unwrap().kind, InsertKind::NewValue { ref name } if name == "FOO"));
        typ(&mut ed, "bar");
        assert_eq!(ed.handle_key(&kp(Key::Enter)), EnvEditorAction::Commit);
        assert!(!ed.is_insert());
        assert_eq!(ed.overlay.set.get("FOO").map(String::as_str), Some("bar"));
        let row = ed.selected_row().expect("selected row");
        assert_eq!((row.name.as_str(), row.kind, ed.selected), ("FOO", EnvRowKind::New, 0));
        for bad in ["1BAD", "with space", "FOO"] {
            let mut ed = EnvEditor::open(BTreeMap::from([("FOO".into(), "1".into())]), EnvOverlay::default());
            ed.handle_key(&kp(Key::Char('n')));
            typ(&mut ed, bad);
            assert_eq!(ed.handle_key(&kp(Key::Enter)), EnvEditorAction::None);
            assert!(ed.is_insert(), "bad name accepted: {bad:?}");
            assert!(matches!(ed.insert.as_ref().unwrap().kind, InsertKind::NewName));
            assert!(ed.notice.is_some(), "missing notice for {bad:?}");
            assert!(ed.overlay.set.is_empty() && ed.overlay.unset.is_empty());
        }
    }

    #[test]
    fn editor_insert_modes_and_multiline_value() {
        let mut ed = EnvEditor::open(BTreeMap::from([("A".into(), "hello".into())]), EnvOverlay::default());
        for (mode, before, typed, after) in [
            ('i', "hello", "X", "Xhello"),
            ('a', "Xhello", "Y", "XYhello"),
            ('A', "XYhello", "!", "XYhello!"),
            ('I', "XYhello!", "$", "$XYhello!"),
        ] {
            assert_eq!(ed.handle_key(&kp(Key::Char(mode))), EnvEditorAction::None);
            assert!(ed.is_insert(), "mode {mode} did not enter insert");
            let ins = ed.insert.as_ref().unwrap();
            assert_eq!((ins.text.lines().join("").as_str(), &ins.kind), (before, &InsertKind::Value { index: 0 }), "mode {mode}");
            typ(&mut ed, typed);
            assert_eq!(ed.handle_key(&kp(Key::Esc)), EnvEditorAction::Commit);
            assert!(!ed.is_insert());
            assert_eq!(ed.selected_row().unwrap().value, after);
            assert_eq!(ed.overlay.set.get("A").map(String::as_str), Some(after));
        }
        ed.reset_to(EnvOverlay::default());
        ed.insert = Some(InsertState { kind: InsertKind::Value { index: 0 }, text: TextArea::from(["a\nb"]) });
        assert_eq!(ed.handle_key(&kp(Key::Enter)), EnvEditorAction::None);
        assert!(ed.is_insert() && ed.notice.is_some());
        assert_eq!(ed.selected_row().unwrap().value, "hello");
        assert_eq!(ed.overlay.set.get("A"), None);
    }

    #[test]
    fn editor_dd_unset_restore_and_x() {
        let base = BTreeMap::from([("A".into(), "1".into()), ("B".into(), "2".into())]);
        let mut ed = EnvEditor::open(base, EnvOverlay::default());
        assert_eq!(ed.handle_key(&kp(Key::Char('d'))), EnvEditorAction::None); assert!(ed.pending_d);
        ed.handle_key(&kp(Key::Char('j'))); assert!(!ed.pending_d && ed.selected == 1);
        ed.handle_key(&kp(Key::Char('d'))); assert!(ed.pending_d);
        ed.handle_key(&kp(Key::Char('k')));
        assert!(!ed.pending_d && ed.selected == 0 && ed.rows.len() == 2);
        ed.handle_key(&kp(Key::Char('d')));
        assert_eq!(ed.handle_key(&kp(Key::Char('d'))), EnvEditorAction::Commit);
        assert!(!ed.pending_d && ed.overlay.unset.contains("A"));
        let row = ed.selected_row().unwrap(); assert_eq!((row.name.as_str(), row.kind, row.value.as_str()), ("A", EnvRowKind::Unset, "1"));
        assert_eq!(ed.handle_key(&kp(Key::Char('r'))), EnvEditorAction::Commit);
        assert!(!ed.overlay.unset.contains("A"));
        assert_eq!(ed.selected_row().unwrap().kind, EnvRowKind::Inherited);
        ed.overlay.set_var("C", "3");
        let ov = ed.overlay.clone(); ed.reset_to(ov);
        ed.selected = ed.rows.iter().position(|r| r.name == "C").unwrap();
        ed.handle_key(&kp(Key::Char('d')));
        assert_eq!(ed.handle_key(&kp(Key::Char('d'))), EnvEditorAction::Commit);
        assert!(!ed.rows.iter().any(|r| r.name == "C"));
        assert!(!ed.overlay.set.contains_key("C") && !ed.overlay.unset.contains("C"));
        let mut ed = EnvEditor::open(BTreeMap::from([("A".into(), "aé😀b".into())]), EnvOverlay::default());
        ed.cursor_col = 1;
        assert_eq!(ed.handle_key(&kp(Key::Char('x'))), EnvEditorAction::Commit);
        assert_eq!(ed.selected_row().unwrap().value, "a😀b");
        assert_eq!(ed.overlay.set.get("A").map(String::as_str), Some("a😀b"));
        let mut ed = EnvEditor::open(BTreeMap::from([("E".into(), "".into())]), EnvOverlay::default());
        assert_eq!(ed.handle_key(&kp(Key::Char('x'))), EnvEditorAction::None);
        assert_eq!(ed.selected_row().unwrap().value, "");
        assert!(ed.overlay.set.is_empty());
    }

    #[test]
    fn editor_click_maps_cell_to_row_and_enters_insert() {
        let base: BTreeMap<String, String> = [("A", "1"), ("B", "2"), ("C", "3")].into_iter().map(|(k, v)| (k.into(), v.into())).collect();
        let mut ed = EnvEditor::open(base, EnvOverlay::default());
        ed.list_rect = Rect { x: 5, y: 3, width: 20, height: 10 };
        ed.scroll_start = 1;
        assert!(!ed.click(4, 3) && !ed.click(5, 13));
        assert!(!ed.is_insert() && ed.selected == 0);
        assert!(ed.click(6, 4));
        assert_eq!((ed.selected, ed.selected_row().unwrap().name.as_str()), (2, "C"));
        assert!(ed.is_insert());
        let ins = ed.insert.as_ref().unwrap(); assert_eq!((&ins.kind, ins.text.lines().join("").as_str()), (&InsertKind::Value { index: 2 }, "3"));
    }

    #[test]
    fn app_palette_command_opens_env_editor() {
        let _guard = crate::pty::lock_pty_tests();
        let dir = temp_dir("app");
        let cfg = Config {
            source: Some(dir.join("config.toml")),
            commands: crate::config::Commands { db: dir.join("commands.db").to_string_lossy().into_owned() }, ..Default::default()
        };
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let (wake, _rx) = crossbeam_channel::unbounded::<()>();
        let mut app = App::new(cfg, Some(dir.join("layout.toml")), rt.handle(), &wake, None, None, false).expect("app boots");
        assert_eq!(app.mode(), Mode::Normal);
        app.run_command(Command::EnvEditor);
        assert_eq!(app.mode(), Mode::EnvEditor);
        assert!(app.env_editor_mut().is_some());
        for w in &mut app.workspaces { w.kill_all(); }
        drop(app); rt.shutdown_background();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

mod keys_tests {
    #![allow(unused_imports)]
    use crate::keys::*;
    use std::ops::{BitOr, BitOrAssign};
    use winit::event::ElementState;
    use winit::event::KeyEvent as WinitKeyEvent;
    use winit::keyboard::{Key as WinitKey, NamedKey};
    use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;

        fn press(key: Key, mods: Mods) -> KeyPress {
            KeyPress {
                key,
                mods,
                text: None,
                kind: KeyKind::Press,
            }
        }

        #[test]
        fn control_chars_normalize_to_letters() {
            assert_eq!(control_to_letter('\u{f}'), 'o');
            assert_eq!(control_to_letter('\u{1}'), 'a');
            assert_eq!(control_to_letter('x'), 'x');
            // Binding matches either representation.
            assert!(matches(
                &press(Key::Char('o'), Mods::CONTROL),
                "ctrl+o"
            ));
        }

        #[test]
        fn classify_char_handles_all_representations() {
            // ctrl+o as a bare C0 char, no CONTROL flag: gains CONTROL.
            let (k, m) = classify_char('\u{f}', Mods::empty()).unwrap();
            assert_eq!(k, Key::Char('o'));
            assert!(m.contains(Mods::CONTROL));
            assert!(matches(
                &KeyPress {
                    key: k,
                    mods: m,
                    text: None,
                    kind: KeyKind::Press,
                },
                "ctrl+o"
            ));
            // ctrl+o as the letter with CONTROL.
            let (k, m) = classify_char('o', Mods::CONTROL).unwrap();
            assert_eq!(k, Key::Char('o'));
            assert!(m.contains(Mods::CONTROL));
            // Plain letter and space pass through.
            assert_eq!(classify_char('v', Mods::empty()).unwrap().0, Key::Char('v'));
            assert_eq!(classify_char(' ', Mods::empty()).unwrap().0, Key::Space);
            // ctrl+space (NUL) becomes Space + CONTROL.
            let (k, m) = classify_char('\0', Mods::empty()).unwrap();
            assert_eq!(k, Key::Space);
            assert!(m.contains(Mods::CONTROL));
        }

        #[test]
        fn ctrl_alt_tolerates_altgr() {
            // AltGr: press reports ALT only, spec asks for CONTROL|ALT.
            let mut only_alt = Mods::empty();
            only_alt.insert(Mods::ALT);
            assert!(matches(
                &press(Key::Char('s'), only_alt),
                "ctrl+alt+s"
            ));
            // Normal ctrl+alt still matches too.
            let mut both = Mods::empty();
            both.insert(Mods::CONTROL);
            both.insert(Mods::ALT);
            assert!(matches(&press(Key::Char('s'), both), "ctrl+alt+s"));
            // But alt-only must not satisfy a plain ctrl binding.
            assert!(!matches(&press(Key::Char('s'), only_alt), "ctrl+s"));
        }

        /// Ctrl+Alt+Shift+<letter> on an AltGr layout arrives with an
        /// `Unidentified` logical key; the modifier-free fallback must resolve it
        /// so the binding is not dropped.
        #[test]
        fn altgr_unidentified_uses_modifier_free_key() {
            use winit::keyboard::NativeKey;

            let unidentified = WinitKey::Unidentified(NativeKey::Unidentified);
            let base = WinitKey::Character("s".into());
            assert_eq!(resolve_logical(&unidentified, &base), base);

            // A resolvable logical key is kept (real AltGr characters survive).
            let euro = WinitKey::Character("\u{20ac}".into());
            assert_eq!(resolve_logical(&euro, &base), euro);

            // The resolved Char('s') plus control/shift/alt matches the binding.
            let mut mods = Mods::empty();
            mods.insert(Mods::CONTROL);
            mods.insert(Mods::SHIFT);
            mods.insert(Mods::ALT);
            assert!(matches(&press(Key::Char('s'), mods), "ctrl+shift+alt+s"));
        }

        /// A lone dead key (`` ` `` on a US-International layout) reports no text
        /// and an `Unidentified` logical key; it must be dropped so pressing the
        /// key twice yields one backtick, not two. AltGr combos and keys that
        /// carry text are unaffected.
        #[test]
        fn dead_key_without_text_is_dropped() {
            use winit::keyboard::{Key as WinitKey, NativeKey};

            let dead = WinitKey::Unidentified(NativeKey::Unidentified);
            assert!(is_dead_key(&dead, None, Mods::empty()));
            // Shifted dead keys (e.g. `~`) are still dead.
            assert!(is_dead_key(&dead, None, Mods::SHIFT));
            // The combining press carries text: not a dead key.
            assert!(!is_dead_key(&dead, Some("`"), Mods::empty()));
            // AltGr/Alt combos keep the modifier-free fallback.
            assert!(!is_dead_key(&dead, None, Mods::ALT));
            assert!(!is_dead_key(&dead, None, Mods::CONTROL));
            // A resolvable character is never a dead key.
            assert!(!is_dead_key(&WinitKey::Character("`".into()), None, Mods::empty()));
        }

        #[test]
        fn select_mode_binding_matches_ctrl_shift_space() {
            let mut mods = Mods::empty();
            mods.insert(Mods::CONTROL);
            mods.insert(Mods::SHIFT);
            let p = KeyPress {
                key: Key::Space,
                mods,
                text: None,
                kind: KeyKind::Press,
            };
            assert!(matches(&p, "ctrl+shift+space"));
        }

        #[test]
        fn zoom_specs_parse() {
            assert_eq!(parse("ctrl+plus").unwrap().key, Key::Char('+'));
            assert_eq!(parse("ctrl+minus").unwrap().key, Key::Char('-'));
            assert_eq!(parse("ctrl+0").unwrap().key, Key::Char('0'));
        }

        #[test]
        fn arrow_aliases() {
            assert_eq!(parse_key("right_arrow"), Some(Key::Right));
            assert_eq!(parse_key("left_arrow"), Some(Key::Left));
            assert_eq!(parse_key("up_arrow"), Some(Key::Up));
            assert_eq!(parse_key("down_arrow"), Some(Key::Down));
            assert!(matches(
                &press(Key::Right, Mods::CONTROL | Mods::SHIFT),
                "ctrl+shift+right_arrow"
            ));
        }

        #[test]
        fn parse_ctrl_q() {
            let b = parse("ctrl+q").unwrap();
            assert_eq!(b.key, Key::Char('q'));
            assert!(b.mods.contains(Mods::CONTROL));
        }

        /// The letter `f` is a key like any other; only `f<digits>` is a
        /// function key.
        #[test]
        fn letter_f_binds_and_function_keys_parse() {
            assert_eq!(parse("ctrl+f").unwrap().key, Key::Char('f'));
            assert_eq!(parse("alt+shift+f").unwrap().key, Key::Char('f'));
            assert_eq!(parse_key("f1"), Some(Key::F(1)));
            assert_eq!(parse_key("f12"), Some(Key::F(12)));
            assert_eq!(parse_key("f24"), Some(Key::F(24)));
            assert_eq!(parse_key("f0"), None);
            assert_eq!(parse_key("f25"), None);
            assert_eq!(parse_key("f1x"), None);
            assert_eq!(parse_key("foo"), None);
            assert!(matches(&press(Key::Char('f'), Mods::CONTROL), "ctrl+f"));
        }

        /// F-keys use the xterm sequences, not `ESC [ <n> ~` (which is
        /// Home/Insert/Delete/End/PageUp/PageDown for small n).
        /// With DECCKM (application cursor keys) on, unmodified cursor keys use
        /// SS3 — vim, less and fzf set it and misread `ESC [` arrows otherwise.
        #[test]
        fn application_cursor_mode_uses_ss3() {
            let none = Mods::empty();
            let up = press(Key::Up, none);
            assert_eq!(to_bytes_in_mode(&up, true), b"\x1bOA".to_vec());
            assert_eq!(to_bytes_in_mode(&up, false), b"\x1b[A".to_vec());
            assert_eq!(to_bytes_in_mode(&press(Key::Left, none), true), b"\x1bOD".to_vec());
            assert_eq!(to_bytes_in_mode(&press(Key::Home, none), true), b"\x1bOH".to_vec());
            assert_eq!(to_bytes_in_mode(&press(Key::End, none), true), b"\x1bOF".to_vec());
            // Modified cursor keys keep the CSI form in both modes.
            let ctrl_up = press(Key::Up, Mods::CONTROL);
            assert_eq!(to_bytes_in_mode(&ctrl_up, true), b"\x1b[1;5A".to_vec());
            // Unrelated keys are unaffected.
            assert_eq!(
                to_bytes_in_mode(&press(Key::PageUp, none), true),
                to_bytes(&press(Key::PageUp, none))
            );
        }

        #[test]
        fn function_keys_use_xterm_encoding() {
            let f = |n, mods| to_bytes(&press(Key::F(n), mods));
            let none = Mods::empty();
            assert_eq!(f(1, none), b"\x1bOP".to_vec());
            assert_eq!(f(4, none), b"\x1bOS".to_vec());
            assert_eq!(f(5, none), b"\x1b[15~".to_vec());
            assert_eq!(f(6, none), b"\x1b[17~".to_vec());
            assert_eq!(f(10, none), b"\x1b[21~".to_vec());
            assert_eq!(f(11, none), b"\x1b[23~".to_vec());
            assert_eq!(f(12, none), b"\x1b[24~".to_vec());
            assert_eq!(f(20, none), b"\x1b[34~".to_vec());
            // Modifiers: shift+F1 = CSI 1;2 P, ctrl+F5 = CSI 15;5 ~.
            assert_eq!(f(1, Mods::SHIFT), b"\x1b[1;2P".to_vec());
            assert_eq!(f(5, Mods::CONTROL), b"\x1b[15;5~".to_vec());
            // Never another key's sequence.
            assert!(f(24, none).is_empty());
        }

        #[test]
        fn ctrl_binding_ignores_case() {
            assert!(matches(
                &press(Key::Char('b'), Mods::CONTROL),
                "ctrl+B"
            ));
            assert!(matches(
                &press(Key::Char('B'), Mods::CONTROL | Mods::SHIFT),
                "ctrl+b"
            ));
        }

        #[test]
        fn matches_any_hits_each_binding() {
            let specs = vec!["ctrl+q".to_string(), "alt+q".to_string()];
            assert!(matches_any(&press(Key::Char('q'), Mods::CONTROL), &specs));
            assert!(matches_any(&press(Key::Char('q'), Mods::ALT), &specs));
            assert!(!matches_any(&press(Key::Char('q'), Mods::empty()), &specs));
            let empty: Vec<String> = Vec::new();
            assert!(!matches_any(&press(Key::Char('q'), Mods::CONTROL), &empty));
        }

        #[test]
        fn match_ignores_char_shift() {
            assert!(matches(
                &press(Key::Char('q'), Mods::CONTROL),
                "ctrl+q"
            ));
            assert!(!matches(
                &press(Key::Char('q'), Mods::CONTROL),
                "ctrl+w"
            ));
        }

        /// A spec that asks for SHIFT requires it, so ctrl+r and ctrl+shift+r are
        /// different bindings (while ctrl+B still matches ctrl+b).
        #[test]
        fn explicit_shift_spec_is_required() {
            assert!(matches(
                &press(Key::Char('r'), Mods::CONTROL | Mods::SHIFT),
                "ctrl+shift+r"
            ));
            assert!(!matches(
                &press(Key::Char('r'), Mods::CONTROL),
                "ctrl+shift+r"
            ));
        }

        #[test]
        fn shift_pageup_spec() {
            let b = parse("shift+pageup").unwrap();
            assert_eq!(b.key, Key::PageUp);
            assert!(b.mods.contains(Mods::SHIFT));
            assert!(matches(&press(Key::PageUp, Mods::SHIFT), "shift+pageup"));
        }

        /// Alt+Tab is an OS window-switch shortcut: Windows delivers the Tab
        /// press to the app before stealing focus, and the stray `\t` would land
        /// in the shell's input line. Swallow it so it never reaches the pane.
        #[test]
        fn alt_tab_is_swallowed() {
            use winit::keyboard::{Key as WinitKey, NamedKey};

            let tab = WinitKey::Named(NamedKey::Tab);
            let mut alt = Mods::empty();
            alt.insert(Mods::ALT);
            assert!(is_os_shortcut(&tab, alt));
            assert!(!is_os_shortcut(&tab, Mods::empty()));
            let mut shift = Mods::empty();
            shift.insert(Mods::SHIFT);
            assert!(!is_os_shortcut(&tab, shift));
            // Other keys are not affected.
            let esc = WinitKey::Named(NamedKey::Escape);
            assert!(!is_os_shortcut(&esc, alt));
        }

        #[test]
        fn ctrl_bytes() {
            assert_eq!(ctrl_byte('a'), Some(1));
            assert_eq!(ctrl_byte('q'), Some(17));
            assert_eq!(to_bytes(&press(Key::Enter, Mods::empty())), vec![b'\r']);
            assert_eq!(to_bytes(&press(Key::Up, Mods::empty())), b"\x1b[A".to_vec());
        }

        /// Navigation keys carry modifiers (word movement, selection).
        #[test]
        fn modifier_aware_navigation() {
            let ctrl = |k| press(k, Mods::CONTROL);
            assert_eq!(to_bytes(&ctrl(Key::Left)), b"\x1b[1;5D".to_vec());
            assert_eq!(to_bytes(&ctrl(Key::Right)), b"\x1b[1;5C".to_vec());
            assert_eq!(
                to_bytes(&press(Key::Up, Mods::SHIFT)),
                b"\x1b[1;2A".to_vec()
            );
            assert_eq!(
                to_bytes(&press(Key::Right, Mods::CONTROL | Mods::SHIFT)),
                b"\x1b[1;6C".to_vec()
            );
            assert_eq!(to_bytes(&ctrl(Key::Delete)), b"\x1b[3;5~".to_vec());
            assert_eq!(to_bytes(&press(Key::PageUp, Mods::empty())), b"\x1b[5~".to_vec());
        }

        /// Ctrl+Backspace deletes the previous word; plain/alt backspace differ.
        #[test]
        fn ctrl_backspace_kills_word() {
            assert_eq!(to_bytes(&press(Key::Backspace, Mods::CONTROL)), vec![0x17]);
            assert_eq!(to_bytes(&press(Key::Backspace, Mods::empty())), vec![0x7f]);
            assert_eq!(to_bytes(&press(Key::Backspace, Mods::ALT)), vec![0x1b, 0x7f]);
        }

        #[test]
        fn text_is_preferred_for_printables() {
            let p = KeyPress {
                key: Key::Char('A'),
                mods: Mods::SHIFT,
                text: Some("A".into()),
                kind: KeyKind::Press,
            };
            assert_eq!(to_bytes(&p), b"A".to_vec());
        }

        #[test]
        fn alt_prefixes_escape() {
            let p = KeyPress {
                key: Key::Char('x'),
                mods: Mods::ALT,
                text: Some("x".into()),
                kind: KeyKind::Press,
            };
            assert_eq!(to_bytes(&p), b"\x1bx".to_vec());
        }

        /// `win32-input-mode` records carry Vk/Sc/Uc/Kd/Cs/Rc; press has Kd=1 and
        /// release Kd=0 so a held key (slider) can be observed by the child.
        #[cfg(windows)]
        #[test]
        fn win32_bytes_encode_press_and_release() {
            let params = |kind| {
                let p = KeyPress {
                    key: Key::Char('z'),
                    mods: Mods::empty(),
                    text: Some("z".into()),
                    kind,
                };
                let text = String::from_utf8(to_win32_bytes(&p)).unwrap();
                let body = text.strip_prefix("\x1b[").unwrap().strip_suffix("_").unwrap();
                body.split(';').map(str::to_string).collect::<Vec<_>>()
            };
            let down = params(KeyKind::Press);
            let up = params(KeyKind::Release);
            assert_eq!(down.len(), 6);
            assert_eq!(up.len(), 6);
            assert_eq!(down[2], "122"); // UnicodeChar 'z'
            assert_eq!(up[2], "122");
            assert_eq!(down[3], "1"); // bKeyDown
            assert_eq!(up[3], "0"); // key up
            assert!(down[0].parse::<u32>().unwrap() > 0, "virtual key code present");
        }

        /// Ctrl+<letter> must carry the control character (Ctrl+P -> 0x10), not the
        /// base letter, or ConPTY hands a plain letter to the hosted app.
        #[cfg(windows)]
        #[test]
        fn win32_ctrl_letter_uses_control_char() {
            let p = KeyPress {
                key: Key::Char('p'),
                mods: Mods::CONTROL,
                text: Some("p".into()),
                kind: KeyKind::Press,
            };
            let text = String::from_utf8(to_win32_bytes(&p)).unwrap();
            let body = text.strip_prefix("\x1b[").unwrap().strip_suffix("_").unwrap();
            let params: Vec<&str> = body.split(';').collect();
            assert_eq!(params[2], "16", "Ctrl+P must send UnicodeChar 0x10");
            assert_eq!(params[4], "8", "Ctrl state bit set");
        }

}

mod layout_tests {
    #![allow(unused_imports)]
    use crate::layout::*;
    use std::path::Path;
    use serde::{Deserialize, Serialize};
    use crate::workspace::{SplitDir, Workspace};

        #[test]
        fn tree_round_trips_through_toml() {
            let file = LayoutFile {
                workspaces: vec![WsLayout {
                    name: "main".into(),
                    tree: TreeLayout::split(
                        SplitDir::Vertical,
                        0.5,
                        TreeLayout::Pane,
                        TreeLayout::split(
                            SplitDir::Horizontal,
                            0.6,
                            TreeLayout::Pane,
                            TreeLayout::Pane,
                        ),
                    ),
                    dirs: vec![
                        "C:\\proj\\a".to_string(),
                        "C:\\proj\\b".to_string(),
                        "C:\\proj\\c".to_string(),
                    ],
                }],
            };
            let text = toml::to_string_pretty(&file).unwrap();
            let back: LayoutFile = toml::from_str(&text).unwrap();
            assert_eq!(back.workspaces.len(), 1);
            assert_eq!(back.workspaces[0].tree, file.workspaces[0].tree);
            assert_eq!(back.workspaces[0].tree.direction(), SplitDir::Vertical);
            assert_eq!(back.workspaces[0].tree.ratio(), 0.5);
            assert_eq!(back.workspaces[0].dirs, file.workspaces[0].dirs);
            // Old files without `dirs` still parse (empty list -> fallback).
            let legacy = toml::from_str::<LayoutFile>(
                "[[workspaces]]\nname = \"main\"\ntree = \"Pane\"\n",
            )
            .expect("legacy layout parses");
            assert!(legacy.workspaces[0].dirs.is_empty());
        }

        /// Build a workspace, save its layout, reload it and rebuild fresh panes.
        #[test]
        fn workspace_layout_survives_save_and_load() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let handle = rt.handle().clone();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let env = crate::envcfg::EnvOverlay::default();
            let mut ws = Workspace::new("main".into(), "", 200, &handle, &wake, &env).expect("workspace");
            ws.split(SplitDir::Vertical, "", 200, &handle, &env).expect("split");
            ws.split(SplitDir::Horizontal, "", 200, &handle, &env).expect("split");
            let original = ws.tree_layout();

            let file = LayoutFile::from_workspaces(std::slice::from_ref(&ws));
            assert_eq!(file.workspaces[0].dirs.len(), 3);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "termrs-layout-{}-{nanos}.toml",
                std::process::id()
            ));
            file.save(&path).expect("layout saves");

            let loaded = LayoutFile::load(&path).expect("layout loads");
            assert_eq!(loaded.workspaces[0].dirs, file.workspaces[0].dirs);
            let mut rebuilt = loaded.build("", 200, &handle, &wake, &env);
            assert_eq!(rebuilt.len(), 1);
            assert_eq!(rebuilt[0].name, "main");
            assert_eq!(rebuilt[0].tree_layout(), original);
            assert_eq!(rebuilt[0].leaf_ids().len(), 3);
            assert_eq!(rebuilt[0].leaf_cwds(), ws.leaf_cwds());
            ws.kill_all();
            for ws in &mut rebuilt {
                ws.kill_all();
            }
            let _ = std::fs::remove_file(&path);
            rt.shutdown_background();
        }

        /// Panes restart in their saved (configured) directories: distinct dirs
        /// per leaf survive a save/load round-trip and are used as spawn cwds.
        #[test]
        fn workspace_restores_configured_directories() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let handle = rt.handle().clone();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let base = std::env::temp_dir().join(format!("termrs-dirs-{}-{nanos}", std::process::id()));
            let dir_a = base.join("a");
            let dir_b = base.join("b");
            std::fs::create_dir_all(&dir_a).unwrap();
            std::fs::create_dir_all(&dir_b).unwrap();

            let env = crate::envcfg::EnvOverlay::default();
            let mut ws = Workspace::new("main".into(), "", 200, &handle, &wake, &env).expect("workspace");
            ws.split(SplitDir::Vertical, "", 200, &handle, &env).expect("split");
            let ids = ws.leaf_ids();
            assert_eq!(ids.len(), 2);
            ws.pane_mut(ids[0]).unwrap().set_cwd_for_test(dir_a.clone());
            ws.pane_mut(ids[1]).unwrap().set_cwd_for_test(dir_b.clone());

            let file = LayoutFile::from_workspaces(std::slice::from_ref(&ws));
            assert_eq!(file.workspaces[0].dirs.len(), 2);
            let mut rebuilt = file.build("", 200, &handle, &wake, &env);
            assert_eq!(rebuilt.len(), 1);
            let got = rebuilt[0].leaf_cwds();
            assert_eq!(got, vec![dir_a.clone(), dir_b.clone()]);
            // A gone directory falls back instead of failing the restore.
            let mut missing = file.clone();
            missing.workspaces[0].dirs[0] = base.join("gone-missing").to_string_lossy().into_owned();
            let mut rebuilt2 = missing.build("", 200, &handle, &wake, &env);
            assert_eq!(rebuilt2.len(), 1);
            let fallback = std::env::current_dir().unwrap();
            assert_eq!(rebuilt2[0].leaf_cwds()[0], fallback);

            ws.kill_all();
            for ws in &mut rebuilt {
                ws.kill_all();
            }
            for ws in &mut rebuilt2 {
                ws.kill_all();
            }
            let _ = std::fs::remove_dir_all(&base);
            rt.shutdown_background();
        }
}

mod mouse_tests {
    #![allow(unused_imports)]
    use crate::mouse::*;
    use crate::keys::Mods;

        fn sgr(button: u32, release: bool, col: u16, row: u16) -> Vec<u8> {
            encode(button, release, false, col, row, Mods::empty(), MouseEncoding::Sgr)
        }

        #[test]
        fn sgr_press_release_motion_vectors() {
            // Left press at (0,0) -> 1-based (1,1).
            assert_eq!(sgr(0, false, 0, 0), b"\x1b[<0;1;1M".to_vec());
            assert_eq!(
                encode_press(MouseButton::Left, 4, 9, Mods::empty(), MouseEncoding::Sgr),
                b"\x1b[<0;5;10M".to_vec()
            );
            // SGR release carries the released button (left = 0) with `m`,
            // matching xterm/wezterm (what ConPTY and crossterm expect).
            assert_eq!(
                encode_release(MouseButton::Left, 4, 9, Mods::empty(), MouseEncoding::Sgr),
                b"\x1b[<0;5;10m".to_vec()
            );
            assert_eq!(
                encode_release(MouseButton::Right, 4, 9, Mods::empty(), MouseEncoding::Sgr),
                b"\x1b[<2;5;10m".to_vec()
            );
            // Drag adds the motion bit (0 + 32).
            assert_eq!(
                encode_motion(
                    Some(MouseButton::Left),
                    4,
                    9,
                    Mods::empty(),
                    MouseEncoding::Sgr
                ),
                b"\x1b[<32;5;10M".to_vec()
            );
            // Free move reports button 3 with `M`.
            assert_eq!(
                encode_motion(None, 4, 9, Mods::empty(), MouseEncoding::Sgr),
                b"\x1b[<35;5;10M".to_vec()
            );
            // Wheel up/down are buttons 64/65, press-only.
            assert_eq!(
                encode_wheel(true, 0, 0, Mods::empty(), MouseEncoding::Sgr),
                b"\x1b[<64;1;1M".to_vec()
            );
            assert_eq!(
                encode_wheel(false, 79, 24, Mods::empty(), MouseEncoding::Sgr),
                b"\x1b[<65;80;25M".to_vec()
            );
            // Modifiers OR into the button code: ctrl(16) + left drag (0+32).
            let mut mods = Mods::empty();
            mods.insert(Mods::CONTROL);
            assert_eq!(
                encode_motion(Some(MouseButton::Left), 0, 0, mods, MouseEncoding::Sgr),
                b"\x1b[<48;1;1M".to_vec()
            );
            // Middle and right buttons.
            assert_eq!(sgr(1, false, 0, 0), b"\x1b[<1;1;1M".to_vec());
            assert_eq!(sgr(2, false, 0, 0), b"\x1b[<2;1;1M".to_vec());
        }

        #[test]
        fn x10_and_utf8_vectors() {
            // Left press at (4,9): ESC M, 32+0, 32+5, 32+10.
            assert_eq!(
                encode_press(MouseButton::Left, 4, 9, Mods::empty(), MouseEncoding::X10),
                vec![0x1b, b'[', b'M', 32, 37, 42]
            );
            // X10 release keeps the button-3 marker (no room for the button).
            assert_eq!(
                encode_release(MouseButton::Left, 4, 9, Mods::empty(), MouseEncoding::X10),
                vec![0x1b, b'[', b'M', 35, 37, 42]
            );
            // X10 has no modifier bits: shift is ignored.
            let mut mods = Mods::empty();
            mods.insert(Mods::SHIFT);
            assert_eq!(
                encode_press(MouseButton::Left, 0, 0, mods, MouseEncoding::X10),
                vec![0x1b, b'[', b'M', 32, 33, 33]
            );
            // X10 clamps coordinates to one byte.
            assert_eq!(
                encode_press(MouseButton::Left, 500, 500, Mods::empty(), MouseEncoding::X10),
                vec![0x1b, b'[', b'M', 32, 255, 255]
            );
            // UTF-8 encodes coordinates as raw codepoints, not ASCII digits:
            // col 4 -> 5 (one byte 0x05), row 9 -> 10 (one byte 0x0A).
            assert_eq!(
                encode_press(MouseButton::Left, 4, 9, Mods::empty(), MouseEncoding::Utf8),
                vec![0x1b, b'[', b'M', 32, 5, 10]
            );
            // Large coordinates become multibyte sequences (301 -> U+012D).
            assert_eq!(
                encode_press(MouseButton::Left, 300, 9, Mods::empty(), MouseEncoding::Utf8),
                vec![0x1b, b'[', b'M', 32, 0xC4, 0xAD, 10]
            );
            // Wheel in X10: 32+64 / 32+65.
            assert_eq!(
                encode_wheel(true, 0, 0, Mods::empty(), MouseEncoding::X10),
                vec![0x1b, b'[', b'M', 96, 33, 33]
            );
        }

        #[test]
        fn url_middle_and_edges() {
            let lines = vec!["see https://example.com/a?b=1 here".to_string()];
            assert_eq!(
                find_url(&lines, 0, 10),
                Some("https://example.com/a?b=1".to_string())
            );
            // First and last char of the URL.
            assert_eq!(
                find_url(&lines, 0, 4),
                Some("https://example.com/a?b=1".to_string())
            );
            assert_eq!(
                find_url(&lines, 0, 28),
                Some("https://example.com/a?b=1".to_string())
            );
            // Just outside either end: nothing.
            assert_eq!(find_url(&lines, 0, 3), None);
            assert_eq!(find_url(&lines, 0, 29), None);
            // No URL on this row / out of range.
            assert_eq!(find_url(&["plain text".to_string()], 0, 2), None);
            assert_eq!(find_url(&lines, 3, 0), None);
            assert_eq!(find_url(&lines, 0, 500), None);
        }

        #[test]
        fn url_trims_punctuation_and_balances_parens() {
            // Trailing sentence punctuation is not part of the link.
            let lines = vec!["go https://example.com/x., next".to_string()];
            assert_eq!(
                find_url(&lines, 0, 5),
                Some("https://example.com/x".to_string())
            );
            // Balanced parens (Wikipedia style) are kept...
            let lines = vec!["a https://en.wikipedia.org/wiki/X_(thing) ok".to_string()];
            assert_eq!(
                find_url(&lines, 0, 30),
                Some("https://en.wikipedia.org/wiki/X_(thing)".to_string())
            );
            // ...while an extra closer from surrounding prose is dropped.
            let lines = vec!["(see https://example.com/y))".to_string()];
            assert_eq!(
                find_url(&lines, 0, 10),
                Some("https://example.com/y".to_string())
            );
            // www. gains a scheme.
            let lines = vec!["open www.example.org/a!".to_string()];
            assert_eq!(
                find_url(&lines, 0, 7),
                Some("https://www.example.org/a".to_string())
            );
            // Bare markers with nothing after them are not links.
            let lines = vec!["go https:// next".to_string()];
            assert_eq!(find_url(&lines, 0, 5), None);
            let lines = vec!["visit www. now".to_string()];
            assert_eq!(find_url(&lines, 0, 7), None);
        }

        #[test]
        fn openable_rejects_non_http() {
            assert!(is_openable_url("https://example.com"));
            assert!(is_openable_url("http://localhost:3000/x"));
            assert!(!is_openable_url(""));
            assert!(!is_openable_url("https://"));
            assert!(!is_openable_url("file:///etc/passwd"));
            assert!(!is_openable_url("ftp://example.com"));
            assert!(!is_openable_url("javascript:alert(1)"));
            assert!(!is_openable_url("www.example.com"));
            assert!(!is_openable_url("https://exa mple.com"));
        }
}

mod workspace_tests {
    #![allow(unused_imports)]
    use crate::workspace::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use crossbeam_channel::Sender;
    use ratatui::layout::Rect;
    use crate::layout::TreeLayout;
    use crate::pty::Pane;

        fn leaf(id: usize) -> Option<Node> {
            Some(Node::Pane(id))
        }

        #[test]
        fn leaves_in_visual_order() {
            let tree = Node::Split {
                dir: SplitDir::Vertical,
                ratio: 0.5,
                first: Box::new(Node::Pane(0)),
                second: Box::new(Node::Split {
                    dir: SplitDir::Horizontal,
                    ratio: 0.5,
                    first: Box::new(Node::Pane(1)),
                    second: Box::new(Node::Pane(2)),
                }),
            };
            let mut out = Vec::new();
            tree.leaves(&mut out);
            assert_eq!(out, vec![0, 1, 2]);
        }

        #[test]
        fn replace_swaps_leaf_for_split() {
            let mut tree = Node::Pane(0);
            let replacement = Node::Split {
                dir: SplitDir::Vertical,
                ratio: 0.5,
                first: Box::new(Node::Pane(0)),
                second: Box::new(Node::Pane(1)),
            };
            assert!(tree.replace(0, replacement));
            let mut out = Vec::new();
            tree.leaves(&mut out);
            assert_eq!(out, vec![0, 1]);
        }

        #[test]
        fn remove_collapses_parent_split() {
            let mut root = Some(Node::Split {
                dir: SplitDir::Vertical,
                ratio: 0.5,
                first: Box::new(Node::Pane(0)),
                second: Box::new(Node::Pane(1)),
            });
            assert!(Node::remove(&mut root, 1));
            // Surviving leaf 0 takes the split's place.
            let mut out = Vec::new();
            root.as_ref().unwrap().leaves(&mut out);
            assert_eq!(out, vec![0]);
        }

        #[test]
        fn remove_last_leaf_empties_root() {
            let mut root = leaf(7);
            assert!(Node::remove(&mut root, 7));
            assert!(Node::is_empty_opt(&root));
        }

        #[test]
        fn remove_missing_leaf_keeps_tree() {
            let mut root = Some(Node::Split {
                dir: SplitDir::Horizontal,
                ratio: 0.5,
                first: Box::new(Node::Pane(0)),
                second: Box::new(Node::Pane(1)),
            });
            assert!(!Node::remove(&mut root, 99));
            let mut out = Vec::new();
            root.as_ref().unwrap().leaves(&mut out);
            assert_eq!(out, vec![0, 1]);
        }

        /// Geometry: left pane focuses right and back; resize moves the ratio.
        #[test]
        fn directional_focus_and_resize() {
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let mut ws = Workspace {
                name: "t".into(),
                panes: Vec::new(),
                root: Some(Node::Split {
                    dir: SplitDir::Vertical,
                    ratio: 0.5,
                    first: Box::new(Node::Pane(0)),
                    second: Box::new(Node::Pane(1)),
                }),
                focused: 0,
                next_id: 2,
                last_done: String::new(),
                activity: 0,
                seen: 0,
                rects: HashMap::from([
                    (0, Rect::new(0, 0, 40, 20)),
                    (1, Rect::new(40, 0, 40, 20)),
                ]),
                tiled: HashMap::from([
                    (0, Rect::new(0, 0, 40, 20)),
                    (1, Rect::new(40, 0, 40, 20)),
                ]),
                zoomed: None,
                focus_seq: 1,
                last_seen: HashMap::from([(0, 1)]),
                wake,
            };
            assert_eq!(ws.focus_direction(Direction::Right), Some(1));
            assert_eq!(ws.focus_direction(Direction::Left), Some(0));
            assert_eq!(ws.focus_direction(Direction::Up), None);
            assert!(ws.resize_focused(Direction::Right, 0.1));
            let Node::Split { ratio, .. } = ws.root.as_ref().unwrap() else {
                panic!("root stays a split");
            };
            assert!((ratio - 0.6).abs() < 1e-6);
            // Up/Down match no side-by-side split.
            assert!(!ws.resize_focused(Direction::Up, 0.1));
        }

        /// Zoom toggles maximize on the focused pane; unzoom reports whether it
        /// cleared anything; removing the zoomed pane clears zoom and refocuses.
        #[test]
        fn zoom_toggle_unzoom_and_guards() {
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let mut ws = Workspace {
                name: "t".into(),
                panes: Vec::new(),
                root: Some(Node::Split {
                    dir: SplitDir::Vertical,
                    ratio: 0.5,
                    first: Box::new(Node::Pane(0)),
                    second: Box::new(Node::Pane(1)),
                }),
                focused: 0,
                next_id: 2,
                last_done: String::new(),
                activity: 0,
                seen: 0,
                rects: HashMap::new(),
                tiled: HashMap::new(),
                zoomed: None,
                focus_seq: 1,
                last_seen: HashMap::from([(0, 1)]),
                wake: wake.clone(),
            };
            assert_eq!(ws.zoomed(), None);
            // Toggle maximizes the focused pane, toggle again restores.
            assert_eq!(ws.toggle_zoom(), Some(0));
            assert_eq!(ws.zoomed(), Some(0));
            assert_eq!(ws.toggle_zoom(), None);
            assert_eq!(ws.zoomed(), None);
            // unzoom reports whether it cleared an active zoom.
            assert!(!ws.unzoom());
            ws.toggle_zoom();
            assert!(ws.unzoom());
            assert!(!ws.unzoom());
            // Removing the zoomed pane clears zoom and moves focus to a survivor.
            ws.toggle_zoom();
            assert!(!ws.remove_leaf(0));
            assert_eq!(ws.zoomed(), None);
            assert_eq!(ws.focused, 1);
            assert_eq!(ws.leaf_ids(), vec![1]);
            // A lone pane cannot zoom: nothing to hide.
            let mut solo = Workspace {
                name: "s".into(),
                panes: Vec::new(),
                root: Some(Node::Pane(0)),
                focused: 0,
                next_id: 1,
                last_done: String::new(),
                activity: 0,
                seen: 0,
                rects: HashMap::new(),
                tiled: HashMap::new(),
                zoomed: None,
                focus_seq: 1,
                last_seen: HashMap::from([(0, 1)]),
                wake,
            };
            assert_eq!(solo.toggle_zoom(), None);
            assert_eq!(solo.zoomed(), None);
            assert!(!solo.unzoom());
        }

        /// Directional focus while zoomed restores and moves in one step, using
        /// the tiled rects (the draw rects only hold the maximized pane).
        #[test]
        fn zoomed_focus_direction_restores_and_moves() {
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let tiled = HashMap::from([
                (0, Rect::new(0, 0, 40, 20)),
                (1, Rect::new(40, 0, 40, 20)),
            ]);
            let mut ws = Workspace {
                name: "t".into(),
                panes: Vec::new(),
                root: Some(Node::Split {
                    dir: SplitDir::Vertical,
                    ratio: 0.5,
                    first: Box::new(Node::Pane(0)),
                    second: Box::new(Node::Pane(1)),
                }),
                focused: 0,
                next_id: 2,
                last_done: String::new(),
                activity: 0,
                seen: 0,
                // Draw rects hold only the maximized pane, as ui leaves them.
                rects: HashMap::from([(0, Rect::new(0, 0, 80, 20))]),
                tiled,
                zoomed: Some(0),
                focus_seq: 1,
                last_seen: HashMap::from([(0, 1)]),
                wake,
            };
            // Right: restores and lands on pane 1.
            assert_eq!(ws.focus_direction(Direction::Right), Some(1));
            assert_eq!(ws.zoomed(), None);
            assert_eq!(ws.focused, 1);
            // Left with nothing that way: still restores, focus stays.
            ws.toggle_zoom();
            assert_eq!(ws.focus_direction(Direction::Right), None);
            assert_eq!(ws.zoomed(), None);
            assert_eq!(ws.focused, 1);
            // No tiled geometry known: restores, cannot move.
            ws.toggle_zoom();
            ws.tiled.clear();
            assert_eq!(ws.focus_direction(Direction::Left), None);
            assert_eq!(ws.zoomed(), None);
        }

        /// Mouse hit-testing maps a cell to the pane whose rect contains it.
        #[test]
        fn pane_at_hit_tests_rects() {
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let mut ws = Workspace {
                name: "t".into(),
                panes: Vec::new(),
                root: None,
                focused: 0,
                next_id: 0,
                last_done: String::new(),
                activity: 0,
                seen: 0,
                rects: HashMap::from([
                    (0, Rect::new(0, 0, 40, 20)),
                    (1, Rect::new(40, 0, 40, 20)),
                ]),
                tiled: HashMap::from([
                    (0, Rect::new(0, 0, 40, 20)),
                    (1, Rect::new(40, 0, 40, 20)),
                ]),
                zoomed: None,
                focus_seq: 1,
                last_seen: HashMap::from([(0, 1)]),
                wake,
            };
            assert_eq!(ws.pane_at(10, 5), Some(0));
            assert_eq!(ws.pane_at(45, 5), Some(1));
            assert_eq!(ws.pane_at(90, 5), None);
            assert_eq!(ws.pane_at(10, 25), None);
            ws.rects.clear();
            assert_eq!(ws.pane_at(0, 0), None);
        }

        /// Nesting depth counts `Split` levels iteratively (no recursion, so the
        /// validator itself cannot overflow on a hostile layout file).
        #[test]
        fn layout_depth_counts_nesting() {
            use crate::layout::TreeLayout;

            let mut tree = TreeLayout::Pane;
            assert_eq!(crate::workspace::layout_depth(&tree), 0);
            for expected in 1..=(crate::workspace::MAX_LAYOUT_DEPTH + 8) {
                tree = TreeLayout::split(SplitDir::Vertical, 0.5, tree, TreeLayout::Pane);
                assert_eq!(crate::workspace::layout_depth(&tree), expected);
            }
        }
}

mod crate_tests {

    #![allow(unused_imports)]
    use crate::*;
    use clap::Parser;
        use crate::{directory_argument, percent_decode, resolve_launch_args};

        #[test]
        fn percent_decoding_keeps_invalid_sequences() {
            assert_eq!(percent_decode("a%20b"), "a b");
            assert_eq!(percent_decode("%E2%9C%93"), "\u{2713}");
            assert_eq!(percent_decode("100%"), "100%");
            assert_eq!(percent_decode("%zz"), "%zz");
        }

        #[test]
        fn only_a_single_directory_is_a_cwd() {
            let dir = std::env::temp_dir();
            let as_uri = format!(
                "file://{}",
                dir.display().to_string().replace(' ', "%20")
            );
            assert!(directory_argument(&as_uri).is_some());
            assert!(directory_argument("definitely-not-a-directory-xyz").is_none());
            // Two arguments are always a command line, never a cwd.
            assert_eq!(
                resolve_launch_args(&["nvim".into(), "file.txt".into()]).unwrap(),
                Some("nvim file.txt".into())
            );
            assert_eq!(resolve_launch_args(&[]).unwrap(), None);
        }
}

mod font_tests {
    #![allow(unused_imports)]
    use crate::font::*;
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    #[test]
    fn ligature_features_lose_their_lookups() {
        // One-table sfnt: GSUB with a `calt` and a `ccmp` feature, one lookup each.
        let mut font = vec![0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        font.extend_from_slice(b"GSUB");
        font.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 28, 0, 0, 0, 36]);
        font.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 10, 0, 0]);
        font.extend_from_slice(&[0, 2]);
        font.extend_from_slice(b"calt");
        font.extend_from_slice(&[0, 14]);
        font.extend_from_slice(b"ccmp");
        font.extend_from_slice(&[0, 20]);
        font.extend_from_slice(&[0, 0, 0, 1, 0, 0]);
        font.extend_from_slice(&[0, 0, 0, 1, 0, 0]);
        let mut expected = font.clone();
        expected[28 + 10 + 14 + 3] = 0; // only the `calt` lookup count
        disable_ligatures(&mut font);
        assert_eq!(font, expected);

        // Truncated or garbage input is left alone, not a panic.
        for len in 0..font.len() {
            disable_ligatures(&mut font[..len].to_vec());
        }
    }

        fn unique_dir(tag: &str) -> std::path::PathBuf {
            let dir = std::env::temp_dir().join(format!(
                "termrs-fonts-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        fn char_width(bytes: &[u8], size: u32) -> u32 {
            match advance_ratio(bytes) {
                Some((adv, height)) => (adv * size as f32 / height) as u32,
                None => 0,
            }
        }

        /// `normalize_fallback_metrics` never lowers the cell width a fallback
        /// would impose, so the primary font wins the `min` and cells stay 2:1.
        #[test]
        fn normalize_fallback_metrics_keeps_primary_width() {
            // Real primary + fallbacks when installed (vacuous otherwise).
            let Some(primary_path) = candidates().into_iter().find(|p| p.is_file()) else {
                return;
            };
            let primary = std::fs::read(&primary_path).unwrap();
            if advance_ratio(&primary).is_none() {
                return;
            }
            let target_w = char_width(&primary, 26);
            for p in fallback_candidates().into_iter().filter(|p| p.is_file()) {
                let mut b = std::fs::read(&p).unwrap();
                let before = char_width(&b, 26);
                normalize_fallback_metrics(&primary, &mut b);
                let after = char_width(&b, 26);
                assert!(
                    after >= before,
                    "{} shrank: {before} -> {after}",
                    p.display()
                );
                assert!(
                    after >= target_w,
                    "{} still narrower than primary ({after} < {target_w})",
                    p.display()
                );
            }
        }

        #[test]
        fn font_file_extension_check() {
            assert!(is_font_file(std::path::Path::new("a.ttf")));
            assert!(is_font_file(std::path::Path::new("B.OTF")));
            assert!(is_font_file(std::path::Path::new("c.ttc")));
            assert!(!is_font_file(std::path::Path::new("d.txt")));
            assert!(!is_font_file(std::path::Path::new("e.ttf.bak")));
            assert!(!is_font_file(std::path::Path::new("noext")));
        }

        /// Recursive scan finds font files, ignores the rest, sorts by name
        /// and dedupes overlapping directories.
        #[test]
        fn scan_dirs_finds_sorts_and_dedupes() {
            let dir = unique_dir("scan");
            let sub = dir.join("sub");
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(dir.join("Zeta.ttf"), b"x").unwrap();
            std::fs::write(dir.join("alpha.otf"), b"x").unwrap();
            std::fs::write(sub.join("mid.ttc"), b"x").unwrap();
            std::fs::write(dir.join("notes.txt"), b"x").unwrap();

            let found = scan_dirs(&[dir.clone(), sub.clone(), dir.clone()]);
            let names: Vec<&str> = found.iter().map(|e| e.name.as_str()).collect();
            assert_eq!(names, vec!["alpha", "mid", "Zeta"]);
            assert!(found.iter().all(|e| e.path.is_absolute() || e.path.starts_with(&dir)));

            let _ = std::fs::remove_dir_all(&dir);
        }

        /// Missing directories scan to nothing (no panic, no error).
        #[test]
        fn scan_dirs_tolerates_missing_dirs() {
            let missing = std::env::temp_dir().join(format!(
                "termrs-fonts-nope-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            assert!(scan_dirs(&[missing]).is_empty());
        }

        /// The OS-specific directory list is never empty.
        #[test]
        fn system_font_dirs_not_empty() {
            assert!(!system_font_dirs().is_empty());
        }

        /// Fallback paths mirror `load_set`: configured verbatim, else the
        /// existing auto candidates.
        #[test]
        fn fallback_paths_prefers_configured_then_existing() {
            let cfg = vec!["C:\\x.ttf".to_string(), "missing.ttf".to_string()];
            assert_eq!(
                fallback_paths(&cfg),
                vec![
                    std::path::PathBuf::from("C:\\x.ttf"),
                    std::path::PathBuf::from("missing.ttf")
                ]
            );
            for p in fallback_paths(&[]) {
                assert!(p.is_file(), "auto fallback must exist: {}", p.display());
            }
        }

        /// Auto fallbacks collect every readable candidate, monospace first;
        /// missing files are skipped and the total is capped.
        #[test]
        fn collect_auto_fallbacks_orders_and_caps() {
            let dir = unique_dir("fallback");
            let junk = dir.join("a-junk.ttf");
            std::fs::write(&junk, b"readable but not a font").unwrap();
            let junk2 = dir.join("b-junk.ttf");
            std::fs::write(&junk2, b"also not a font").unwrap();
            // A real monospace font when one is installed (vacuous otherwise).
            let real = scan_fonts()
                .into_iter()
                .find(|e| is_monospaced(&e.path).unwrap_or(false))
                .map(|e| {
                    let dest = dir.join("z-real.ttf");
                    std::fs::copy(&e.path, &dest).unwrap();
                    dest
                });
            let missing = dir.join("missing.ttf");
            match real {
                Some(mono) => {
                    // Junk first, monospace later: monospace still sorts first,
                    // junk is kept (backend skips what it cannot parse).
                    let mono_len = std::fs::read(&mono).unwrap().len();
                    let junk_len = std::fs::read(&junk).unwrap().len();
                    let junk2_len = std::fs::read(&junk2).unwrap().len();
                    let got = collect_auto_fallbacks(&[
                        junk.clone(),
                        missing.clone(),
                        mono.clone(),
                        junk2.clone(),
                    ]);
                    let lens: Vec<usize> = got.iter().map(|b| b.len()).collect();
                    assert_eq!(lens, vec![mono_len, junk_len, junk2_len]);
                }
                None => {
                    // No monospace font installed: readable files still load.
                    assert_eq!(collect_auto_fallbacks(&[junk]).len(), 1);
                }
            }
            assert!(collect_auto_fallbacks(&[]).is_empty());
            // Cap: eight readable files collapse to MAX_AUTO_FALLBACKS.
            let mut many = Vec::new();
            for i in 0..8 {
                let p = dir.join(format!("f{i:02}.ttf"));
                std::fs::write(&p, b"x").unwrap();
                many.push(p);
            }
            assert_eq!(collect_auto_fallbacks(&many).len(), MAX_AUTO_FALLBACKS);
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// Monospace probe: garbage and missing files error; a real installed
        /// font (when one exists) parses to a bool.
        #[test]
        fn monospaced_probe_parses_or_errors() {
            let dir = unique_dir("probe");
            let junk = dir.join("junk.ttf");
            std::fs::write(&junk, b"this is not a font").unwrap();
            assert!(is_monospaced(&junk).is_err());
            assert!(is_monospaced(&dir.join("missing.ttf")).is_err());
            let _ = std::fs::remove_dir_all(&dir);

            // Pipeline check against reality (vacuous only with no fonts at all).
            if let Some(first) = scan_fonts().into_iter().next() {
                let r = is_monospaced(&first.path);
                assert!(r.is_ok(), "{}: {r:?}", first.path.display());
            }
        }

        /// Preview raster: garbage/missing/empty inputs error; a real font (when
        /// installed) yields correctly-sized RGBA with actual ink on it.
        #[test]
        fn render_preview_rasters_or_errors() {
            let dir = unique_dir("preview");
            let junk = dir.join("junk.ttf");
            std::fs::write(&junk, b"not a font").unwrap();
            assert!(render_preview(&junk, "T", "b", 24.0, [255, 255, 255], [0, 0, 0]).is_err());
            assert!(render_preview(&dir.join("missing.ttf"), "T", "b", 24.0, [255, 255, 255], [0, 0, 0]).is_err());
            let _ = std::fs::remove_dir_all(&dir);

            if let Some(first) = scan_fonts().into_iter().next() {
                // Empty text is rejected even for a good file.
                assert!(render_preview(&first.path, "  ", " ", 24.0, [255, 255, 255], [0, 0, 0]).is_err());
                let p = render_preview(&first.path, "Ag", "fox 0123", 28.0, [255, 255, 255], [0, 0, 0])
                    .expect("real font rasterizes");
                assert!(p.width > 10 && p.height > 10, "{}x{}", p.width, p.height);
                assert_eq!(p.rgba.len(), (p.width * p.height) as usize * 4);
                // Ink check: some pixel must differ from the background.
                let ink = p
                    .rgba
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|px| px[0] > 10 || px[1] > 10 || px[2] > 10);
                assert!(ink, "preview of {} drew nothing", first.path.display());
            }
        }

        /// Re-applying the same font must reuse the leaked bytes (the GPU keeps
        /// `&'static` data), not leak another copy per load.
        #[test]
        fn identical_font_bytes_are_leaked_once() {
            let a = leak_cached(vec![1, 2, 3, 4]);
            let b = leak_cached(vec![1, 2, 3, 4]);
            assert_eq!(a.as_ptr(), b.as_ptr(), "same content leaked twice");
            let c = leak_cached(vec![1, 2, 3, 5]);
            assert_ne!(a.as_ptr(), c.as_ptr(), "different content must not share");
            assert_eq!(c, &[1, 2, 3, 5]);
        }


}

mod image_view_tests {

    #![allow(unused_imports)]
    use crate::image_view::*;

        fn scratch(tag: &str) -> std::path::PathBuf {
            let dir = std::env::temp_dir().join(format!(
                "termrs-img-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        fn write_png(dir: &std::path::Path, name: &str, w: u32, h: u32) -> String {
            let img = image::RgbaImage::from_pixel(w, h, image::Rgba([1, 2, 3, 255]));
            let path = dir.join(name);
            img.save(&path).unwrap();
            path.to_string_lossy().into_owned()
        }

        #[test]
        fn decodes_normal_image() {
            let dir = scratch("ok");
            let path = write_png(&dir, "tiny.png", 3, 2);
            let px = decode(&path).expect("decode");
            assert_eq!((px.width, px.height), (3, 2));
            assert_eq!(px.data.len(), 3 * 2 * 4);
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// An image wider than the GPU texture limit is downscaled, not rejected
        /// (uploading it as-is aborts the process in wgpu validation).
        #[test]
        fn oversized_image_is_downscaled_to_gpu_limit() {
            let dir = scratch("wide");
            let path = write_png(&dir, "wide.png", MAX_GPU_DIM + 500, 10);
            let px = decode(&path).expect("decode");
            assert_eq!(px.width, MAX_GPU_DIM);
            assert!(px.height >= 1 && px.height <= 10);
            assert_eq!(px.data.len() as u32, px.width * px.height * 4);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn non_image_file_is_an_error() {
            let dir = scratch("bad");
            let path = dir.join("notimage.txt");
            std::fs::write(&path, b"hello").unwrap();
            assert!(decode(&path.to_string_lossy()).is_err());
            assert!(decode(&dir.join("missing.png").to_string_lossy()).is_err());
            let _ = std::fs::remove_dir_all(&dir);
        }
}

mod ui_tests {
    #![allow(unused_imports)]
    use crate::ui::*;
    use ratatui::Frame;
    use ratatui::layout::{Constraint, Direction, Layout, Margin, Rect};
    use ratatui::style::{Color, Modifier, Style};
    use ratatui::text::{Line, Span, Text};
    use ratatui::widgets::{Block, Borders, Clear, Paragraph, StatefulWidget, Wrap};
    use tachyonfx::{CellFilter, EffectTimer, Interpolation, fx};
    use throbber_widgets_tui::Throbber;
    use tui_big_text::{BigText, PixelSize};
    use tui_menu::Menu;
    use tui_term::widget::PseudoTerminal;
    use crate::config::CursorShape;
    use crate::app::{App, HelpRow};
    use crate::config::FxKind;
    use crate::image_gpu::{Dot, snapped_dot_ndc};
    use crate::workspace::{Node, SplitDir};
    use std::sync::Arc;
    use std::sync::Mutex;

        fn area() -> Rect {
            Rect::new(0, 0, 200, 60)
        }

        /// The chrome front leaves no trace once it has passed, and blanks
        /// everything when closing.
        #[test]
        fn metalheart_ends_clean() {
            let rect = Rect::new(0, 0, 30, 8);
            let original = ratatui::buffer::Buffer::filled(rect, ratatui::buffer::Cell::new("a"));
            for (closing, expected) in [(false, "a"), (true, " ")] {
                let mut buf = original.clone();
                let mut effect = metalheart(100, closing, Color::Black).with_area(rect);
                effect.process(tachyonfx::Duration::from_millis(100), &mut buf, rect);
                assert!(buf.content.iter().all(|c| c.symbol() == expected));
            }
        }

        /// Pixel aspect of the fitted inner rect, for assertions.
        fn aspect(rect: Rect, cell_w: f32, cell_h: f32) -> f32 {
            let inner = Block::default().borders(Borders::ALL).inner(rect);
            (inner.width as f32 * cell_w) / (inner.height as f32 * cell_h)
        }

        /// Inner (texture) cells of a popup rect.
        fn inner_of(rect: Rect) -> Rect {
            Block::default().borders(Borders::ALL).inner(rect)
        }

        /// A 16:9 image keeps ~16:9 in pixels and stays inside the max box.
        #[test]
        fn fitted_popup_keeps_wide_aspect() {
            let max = inner_of(image_popup(area()));
            let r = image_popup_fitted(area(), (1600, 900), 10.0, 20.0);
            let a = aspect(r, 10.0, 20.0);
            assert!(
                (a - 16.0 / 9.0).abs() < 0.08,
                "aspect {a} for {r:?}"
            );
            let inner = inner_of(r);
            assert!(inner.x >= max.x && inner.y >= max.y, "inner {inner:?}");
            assert!(inner.x + inner.width <= max.x + max.width);
            assert!(inner.y + inner.height <= max.y + max.height);
            // Width-constrained: fills the box width.
            assert_eq!(inner.width, max.width);
        }

        /// A tall image is height-constrained and centered, not stretched.
        #[test]
        fn fitted_popup_keeps_tall_aspect() {
            let max = inner_of(image_popup(area()));
            let r = image_popup_fitted(area(), (400, 1200), 10.0, 20.0);
            let a = aspect(r, 10.0, 20.0);
            assert!((a - (400.0 / 1200.0)).abs() < 0.08, "aspect {a}");
            let inner = inner_of(r);
            assert_eq!(inner.height, max.height);
            assert!(inner.width < max.width, "inner {inner:?}");
            // Roughly centered horizontally inside the max box.
            let left = inner.x - max.x;
            let right = (max.x + max.width) - (inner.x + inner.width);
            assert!((left as i32 - right as i32).abs() <= 1, "l={left} r={right}");
        }

        /// Degenerate inputs fall back to the plain max box.
        #[test]
        fn fitted_popup_falls_back_when_degenerate() {
            assert_eq!(image_popup_fitted(area(), (0, 0), 10.0, 20.0), image_popup(area()));
            assert_eq!(image_popup_fitted(area(), (100, 100), 0.0, 20.0), image_popup(area()));
            assert_eq!(image_popup_fitted(Rect::new(0, 0, 3, 3), (100, 100), 10.0, 20.0), image_popup(Rect::new(0, 0, 3, 3)));
        }

        fn test_theme() -> crate::config::ThemeColors {
            crate::config::ThemeColors {
                fg: [220, 220, 220],
                bg: [10, 10, 10],
                cursor: None,
                cursor_shape: crate::config::CursorShape::Block,
                accent: None,
            }
        }

        /// A full block becomes a space painted in the glyph color, so the
        /// backend draws a seamless background quad instead of a font glyph.
        #[test]
        fn full_block_becomes_solid_fill() {
            use ratatui::buffer::Buffer;
            let mut buf = Buffer::empty(Rect::new(0, 0, 4, 2));
            buf[(0, 0)].set_symbol("█").set_fg(Color::Green).set_bg(Color::Black);
            buf[(1, 0)].set_symbol("▀").set_fg(Color::Green).set_bg(Color::Black);
            buf[(2, 0)].set_symbol("a").set_fg(Color::Green).set_bg(Color::Black);
            buf[(3, 0)].set_symbol(" ").set_fg(Color::Green).set_bg(Color::Black);
            normalize_block_cells(&mut buf, Rect::new(0, 0, 4, 2), test_theme());
            assert_eq!(buf[(0, 0)].symbol(), " ");
            assert_eq!(buf[(0, 0)].fg, Color::Green);
            assert_eq!(buf[(0, 0)].bg, Color::Green);
            // Halves, text and spaces are untouched.
            assert_eq!(buf[(1, 0)].symbol(), "▀");
            assert_eq!(buf[(2, 0)].symbol(), "a");
            assert_eq!(buf[(3, 0)].symbol(), " ");
        }

        /// `REVERSED` is baked into the fill (the backend must not swap again).
        #[test]
        fn full_block_reversed_uses_bg() {
            use ratatui::buffer::Buffer;
            use ratatui::style::Modifier;
            let mut buf = Buffer::empty(Rect::new(0, 0, 2, 1));
            buf[(0, 0)]
                .set_symbol("█")
                .set_fg(Color::Red)
                .set_bg(Color::Blue);
            buf[(0, 0)].set_style(Style::default().add_modifier(Modifier::REVERSED));
            normalize_block_cells(&mut buf, Rect::new(0, 0, 2, 1), test_theme());
            assert_eq!(buf[(0, 0)].symbol(), " ");
            assert_eq!(buf[(0, 0)].bg, Color::Blue);
            assert!(!buf[(0, 0)].modifier.contains(Modifier::REVERSED));
        }

        /// `Reset` resolves against the theme, like the backend does.
        #[test]
        fn full_block_reset_resolves_theme() {
            use ratatui::buffer::Buffer;
            let mut buf = Buffer::empty(Rect::new(0, 0, 2, 1));
            buf[(0, 0)]
                .set_symbol("█")
                .set_fg(Color::Reset)
                .set_bg(Color::Reset);
            normalize_block_cells(&mut buf, Rect::new(0, 0, 2, 1), test_theme());
            assert_eq!(buf[(0, 0)].symbol(), " ");
            assert_eq!(buf[(0, 0)].bg, Color::Rgb(220, 220, 220));
        }

        /// The Unicode braille bit layout maps to the 2×4 dot grid.
        #[test]
        fn braille_bits_map_to_grid() {
            assert_eq!(braille_dot_cell(0), (0, 0));
            assert_eq!(braille_dot_cell(1), (0, 1));
            assert_eq!(braille_dot_cell(2), (0, 2));
            assert_eq!(braille_dot_cell(3), (1, 0));
            assert_eq!(braille_dot_cell(4), (1, 1));
            assert_eq!(braille_dot_cell(5), (1, 2));
            assert_eq!(braille_dot_cell(6), (0, 3));
            assert_eq!(braille_dot_cell(7), (1, 3));
        }

        /// A braille cell is blanked and becomes one quad per set dot, colored
        /// with the cell foreground; a blank braille and normal text are untouched.
        #[test]
        fn braille_cells_become_dots() {
            use ratatui::buffer::Buffer;
            let mut buf = Buffer::empty(Rect::new(0, 0, 4, 1));
            buf[(0, 0)]
                .set_symbol("\u{28FF}")
                .set_fg(Color::Green)
                .set_bg(Color::Black);
            buf[(1, 0)]
                .set_symbol("\u{2800}")
                .set_fg(Color::White)
                .set_bg(Color::Black);
            buf[(2, 0)]
                .set_symbol("a")
                .set_fg(Color::White)
                .set_bg(Color::Black);
            let out: Arc<Mutex<Vec<Dot>>> = Arc::new(Mutex::new(Vec::new()));
            collect_braille(
                &mut buf,
                Rect::new(0, 0, 4, 1),
                Rect::new(0, 0, 4, 1),
                &out,
                test_theme().fg,
            );
            assert_eq!(buf[(0, 0)].symbol(), " ", "braille glyph blanked");
            assert_eq!(buf[(1, 0)].symbol(), " ", "blank braille blanked");
            assert_eq!(buf[(2, 0)].symbol(), "a", "text untouched");
            let dots = out.lock().unwrap();
            assert_eq!(dots.len(), 8, "U+28FF has all eight dots");
            for d in dots.iter() {
                assert!(d.ndc[0] < d.ndc[2], "positive width");
                assert!(d.ndc[1] > d.ndc[3], "positive height");
                assert_eq!(d.color, srgb_to_linear([0, 205, 0]));
            }
        }

        /// Outside the pane's inner rect nothing is collected.
        #[test]
        fn braille_ignores_outside_inner() {
            use ratatui::buffer::Buffer;
            let mut buf = Buffer::empty(Rect::new(0, 0, 4, 1));
            buf[(3, 0)].set_symbol("\u{28FF}").set_fg(Color::Green);
            let out: Arc<Mutex<Vec<Dot>>> = Arc::new(Mutex::new(Vec::new()));
            collect_braille(
                &mut buf,
                Rect::new(0, 0, 3, 1),
                Rect::new(0, 0, 4, 1),
                &out,
                test_theme().fg,
            );
            assert_eq!(out.lock().unwrap().len(), 0);
            assert_eq!(buf[(3, 0)].symbol(), "\u{28FF}");
        }

        /// Decode a snapped NDC quad back to pixel edges `(left, top, right,
        /// bottom)` for assertions.
        fn braille_px_box(ndc: [f32; 4], sw: f32, sh: f32) -> (f32, f32, f32, f32) {
            let s = snapped_dot_ndc(ndc, sw, sh);
            (
                (s[0] + 1.0) * 0.5 * sw,
                (1.0 - s[1]) * 0.5 * sh,
                (s[2] + 1.0) * 0.5 * sw,
                (1.0 - s[3]) * 0.5 * sh,
            )
        }

        fn assert_whole_px(v: f32) {
            assert!(
                (v - v.round()).abs() < 1e-3,
                "expected a whole pixel edge, got {v}"
            );
        }

        /// Non-square-pixel cell stretch must not give neighbouring dots
        /// different sizes or uneven gaps: snapped quads share one integer
        /// width/height, stay >=1 px apart, and sit on the 2x4 cell grid.
        #[test]
        fn braille_dots_snap_to_uniform_pixels() {
            use ratatui::buffer::Buffer;
            let (cols, rows) = (98u16, 30u16);
            let (sw, sh) = (1280.0f32, 800.0f32);
            let cell_w = sw / cols as f32;
            let cell_h = sh / rows as f32;
            let mut buf = Buffer::empty(Rect::new(0, 0, cols, rows));
            for y in 0..rows {
                for x in 0..cols {
                    buf[(x, y)]
                        .set_symbol("\u{28FF}")
                        .set_fg(Color::Green)
                        .set_bg(Color::Black);
                }
            }
            let out: Arc<Mutex<Vec<Dot>>> = Arc::new(Mutex::new(Vec::new()));
            collect_braille(
                &mut buf,
                Rect::new(0, 0, cols, rows),
                Rect::new(0, 0, cols, rows),
                &out,
                test_theme().fg,
            );
            let dots = out.lock().unwrap();
            assert_eq!(dots.len(), cols as usize * rows as usize * 8);
            let mut size: Option<(f32, f32)> = None;
            for (i, d) in dots.iter().enumerate() {
                let cell_idx = i / 8;
                let bit = (i % 8) as u8;
                let cx = cell_idx % cols as usize;
                let cy = cell_idx / cols as usize;
                let (left, top, right, bottom) = braille_px_box(d.ndc, sw, sh);
                assert_whole_px(left);
                assert_whole_px(top);
                assert_whole_px(right);
                assert_whole_px(bottom);
                let (w, h) = ((right - left).round(), (bottom - top).round());
                assert!(w >= 1.0 && h >= 1.0, "empty dot at bit {bit}");
                match size {
                    None => size = Some((w, h)),
                    Some((ew, eh)) => {
                        assert_eq!((w, h), (ew, eh), "dot size varies at cell ({cx},{cy})");
                    }
                }
                // Centers stay within half a pixel of the ideal 2x4 sub-grid.
                let (dx, dy) = braille_dot_cell(bit);
                let ideal_cx = (cx as f32 + (dx as f32 + 0.5) * 0.5) * cell_w;
                let ideal_cy = (cy as f32 + (dy as f32 + 0.5) * 0.25) * cell_h;
                let got_cx = (left + right) * 0.5;
                let got_cy = (top + bottom) * 0.5;
                assert!((got_cx - ideal_cx).abs() <= 0.5 + 1e-3);
                assert!((got_cy - ideal_cy).abs() <= 0.5 + 1e-3);
                // Neighbouring dots in the cell leave at least one blank pixel.
                let base = cell_idx * 8;
                let right_bit = match bit {
                    0 => Some(3),
                    1 => Some(4),
                    2 => Some(5),
                    6 => Some(7),
                    _ => None,
                };
                let down_bit = match bit {
                    0 => Some(1),
                    1 => Some(2),
                    3 => Some(4),
                    4 => Some(5),
                    _ => None,
                };
                if let Some(rb) = right_bit {
                    let (l1, _, _, _) = braille_px_box(dots[base + rb].ndc, sw, sh);
                    assert!(l1 - right >= 1.0 - 1e-3, "horizontal dots touch at cell ({cx},{cy})");
                }
                if let Some(db) = down_bit {
                    let (_, t1, _, _) = braille_px_box(dots[base + db].ndc, sw, sh);
                    assert!(t1 - bottom >= 1.0 - 1e-3, "vertical dots touch at cell ({cx},{cy})");
                }
            }
            let (w, h) = size.unwrap();
            // The 2:1 cell gives square dots; the stretched cell (2.04:1) still
            // yields the same integer size in both axes here.
            assert_eq!(w, 5.0);
            assert_eq!(h, 5.0);
        }

        /// A single cell's eight dots map to the right braille sub-grid
        /// positions after pixel snapping, inside their cell, and an exact
        /// 2:1 pixel cell yields uniform square dots.
        #[test]
        fn braille_eight_dots_map_inside_cell() {
            use ratatui::buffer::Buffer;
            let (cols, rows) = (100u16, 20u16);
            let (sw, sh) = (1000.0f32, 400.0f32);
            let (cell_w, cell_h) = (10.0f32, 20.0f32);
            let mut buf = Buffer::empty(Rect::new(0, 0, cols, rows));
            buf[(7, 5)].set_symbol("\u{28FF}").set_fg(Color::Green);
            let out: Arc<Mutex<Vec<Dot>>> = Arc::new(Mutex::new(Vec::new()));
            collect_braille(
                &mut buf,
                Rect::new(0, 0, cols, rows),
                Rect::new(0, 0, cols, rows),
                &out,
                test_theme().fg,
            );
            let dots = out.lock().unwrap();
            assert_eq!(dots.len(), 8);
            for (bit, d) in dots.iter().enumerate() {
                let (dx, dy) = braille_dot_cell(bit as u8);
                let (left, top, right, bottom) =
                    braille_px_box(d.ndc, sw, sh);
                assert_eq!(((right - left).round(), (bottom - top).round()), (4.0, 4.0));
                let ideal_cx = (7.0 + (dx as f32 + 0.5) * 0.5) * cell_w;
                let ideal_cy = (5.0 + (dy as f32 + 0.5) * 0.25) * cell_h;
                assert!(((left + right) * 0.5 - ideal_cx).abs() <= 0.5 + 1e-3);
                assert!(((top + bottom) * 0.5 - ideal_cy).abs() <= 0.5 + 1e-3);
                assert!(left >= 7.0 * cell_w - 0.5);
                assert!(right <= 8.0 * cell_w + 0.5);
                assert!(top >= 5.0 * cell_h - 0.5);
                assert!(bottom <= 6.0 * cell_h + 0.5);
            }
        }

        /// Braille cells hidden under an overlay (already replaced by the
        /// overlay's symbol before collection) stay untouched and emit no dots.
        #[test]
        fn braille_under_overlay_not_collected() {
            use ratatui::buffer::Buffer;
            let mut buf = Buffer::empty(Rect::new(0, 0, 2, 1));
            buf[(0, 0)]
                .set_symbol("\u{28FF}")
                .set_fg(Color::Green)
                .set_bg(Color::Black);
            buf[(1, 0)].set_symbol("│").set_fg(Color::White);
            let out: Arc<Mutex<Vec<Dot>>> = Arc::new(Mutex::new(Vec::new()));
            collect_braille(
                &mut buf,
                Rect::new(1, 0, 1, 1),
                Rect::new(0, 0, 2, 1),
                &out,
                test_theme().fg,
            );
            assert_eq!(out.lock().unwrap().len(), 0);
            assert_eq!(buf[(1, 0)].symbol(), "│");
            assert_eq!(buf[(0, 0)].symbol(), "\u{28FF}");
        }
}

mod window_tests {

    #![allow(unused_imports)]
    use crate::window::*;
    use std::num::NonZeroU32;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use crossbeam_channel::{Sender, unbounded};
    use ratatui::Terminal;
    use ratatui::backend::Backend;
    use ratatui_wgpu::{Builder, Dimensions, Font, WgpuBackend};
    use winit::application::ApplicationHandler;
    use winit::dpi::{LogicalSize, PhysicalPosition};
    use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
    use winit::keyboard::ModifiersState;
    use winit::window::{Window, WindowId};
    use crate::app::App;
    use crate::config::Config;
    use crate::image_gpu::Dot;
    use crate::image_gpu::ImagePostProcessor;
    use crate::image_gpu::ProcessorUserData;
    use crate::keys::{self, KeyPress, Mods};
    use crate::ui;
    use std::sync::Mutex;
        use crate::window::{scaled_font_px, take_whole_lines};

        /// Glyph height follows the display DPI, with sane bounds.
        #[test]
        fn font_size_scales_with_dpi() {
            assert_eq!(scaled_font_px(16, 1.0), 16);
            assert_eq!(scaled_font_px(16, 1.5), 24);
            assert_eq!(scaled_font_px(16, 2.0), 32);
            assert_eq!(scaled_font_px(16, 1.25), 20);
            // Broken factors clamp instead of producing 0 or a gigantic glyph.
            assert_eq!(scaled_font_px(16, 0.0), crate::config::MIN_FONT_SIZE);
            assert_eq!(scaled_font_px(16, f64::NAN), crate::config::MIN_FONT_SIZE);
            assert_eq!(scaled_font_px(16, 100.0), crate::config::MAX_FONT_SIZE * 4);
            // Zero/garbage logical sizes get the minimum, not zero.
            assert_eq!(scaled_font_px(0, 1.0), crate::config::MIN_FONT_SIZE);
        }

        /// Fractional deltas accumulate across events instead of flooring to 0.
        #[test]
        fn wheel_accumulates_fractional_lines() {
            let mut acc = 0.0;
            // 8 pixel-scroll events of 0.25 lines = 2 whole lines.
            let mut total = 0;
            for _ in 0..8 {
                total += take_whole_lines(&mut acc, 0.25);
            }
            assert_eq!(total, 2);
            assert!(acc.abs() < 1e-6);
            // A large delta keeps its remainder.
            assert_eq!(take_whole_lines(&mut acc, 3.75), 3);
            assert!((acc - 0.75).abs() < 1e-6);
            // Reverse direction cancels the carried remainder.
            assert_eq!(take_whole_lines(&mut acc, -0.75), 0);
            assert!(acc.abs() < 1e-6);
        }
}

mod ai_tests {
    #![allow(unused_imports)]
    use crate::ai::*;
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

        /// Conversation trimming cuts by bytes; on multi-byte text the naive slice
        /// panicked ("not a char boundary") once a prompt passed 16 kB.
        #[test]
        fn conversation_tail_never_splits_a_char() {
            // 3-byte chars so a 12_000-byte cut lands mid-character for most offsets.
            for pad in 0..4 {
                let s = format!("{}{}", "a".repeat(pad), "€".repeat(6_000));
                let tail = tail_on_boundary(&s, 12_000);
                assert!(tail.len() <= 12_000 && tail.len() > 11_990);
                assert!(tail.chars().all(|c| c == '€' || c == 'a'));
            }
            assert_eq!(tail_on_boundary("short", 12_000), "short");
            assert_eq!(tail_on_boundary("héllo", 4), "llo");
        }

        #[test]
        fn prefers_fenced_block() {
            let a = "Sure!\n```sh\nls -la\n```\nThat lists files.";
            assert_eq!(extract_command(a), "ls -la");
        }

        #[test]
        fn fenced_block_becomes_one_line() {
            let a = "```sh\necho a\necho b\n```";
            assert_eq!(extract_command(a), "echo a echo b");
        }

        /// A real llama-cli chat answer: banner + prose + fenced command.
        #[test]
        fn extracts_from_chat_output() {
            let a = "> a command to show hidden folders\n\
                     To show hidden folders use:\n\n\
                     ```bash\nls -la\n```\n\n\
                     This lists everything.\nExiting...";
            assert_eq!(extract_command(a), "ls -la");
        }

        /// Without a fence, the prompt echo and chatter are skipped.
        #[test]
        fn skips_prompt_echo_and_chatter() {
            let a = "> show hidden files\n    ls -la\nExiting...";
            assert_eq!(extract_command(a), "ls -la");
        }

        #[test]
        fn falls_back_to_last_line() {
            assert_eq!(extract_command("Here you go:\n$ df -h"), "df -h");
            assert_eq!(extract_command("git status\n"), "git status");
        }

        #[test]
        fn strips_bullets_and_backticks() {
            assert_eq!(extract_command("- `echo hi`"), "echo hi");
        }

        #[test]
        fn empty_when_nothing() {
            assert_eq!(extract_command("   \n\n"), "");
        }

        /// End-to-end: the runner spawns through the shell, reads, and extracts.
        #[test]
        fn runs_command_through_shell() {
            let out = run("echo termrs_ai_probe", "", "ignored").unwrap();
            assert_eq!(out, "termrs_ai_probe");
        }

        /// A quoted argument with spaces must reach the program as ONE argument
        /// (regression for "invalid argument: are" when `-p "You are …"` split).
        /// cmd's `for` exposes argument boundaries: one item -> `["a b"]`,
        /// a split would yield `["a]` / `[b"]`.
        #[test]
        fn quoted_argument_with_spaces_stays_one() {
            let out = run(r#"for %i in (c "a b") do @echo [%i]"#, "", "ignored").unwrap();
            assert_eq!(out, r#"["a b"]"#, "argument was split");
        }

        /// End-to-end regression: an unquoted `{question}` must reach the program
        /// as one argument (the "invalid argument: are" case). The argument is
        /// the path of the temp file holding the text.
        #[test]
        fn placeholder_value_stays_one_argument() {
            let out = run(r#"for %i in (-p {question}) do @echo [%i]"#, "", "a b").unwrap();
            assert!(
                out.starts_with('[') && out.ends_with(".txt]") && out.lines().count() == 1,
                "placeholder value was split: {out}"
            );
            assert!(out.contains("termrs-ai-question-"), "not the question file: {out}");
        }

        /// A failing command reports its stderr and the exact line.
        #[test]
        fn reports_failure_with_command() {
            let err = run("this_command_does_not_exist_xyz", "", "q").unwrap_err();
            assert!(err.contains("this_command_does_not_exist_xyz"), "err: {err}");
        }

        /// `{prompt}` / `{question}` become paths to temp files holding the
        /// text, never the text itself in the shell line. The files are removed
        /// when the guard is dropped.
        #[test]
        fn substitutes_prompt_and_question() {
            let prompt = "SYS\n\nGoal text";
            let question = "list files";
            let line = r#"aichat -f {prompt} {question}"#;
            let (files, out, had) = apply_placeholders(line, prompt, question).unwrap();
            assert!(had);
            assert!(!out.contains("list files"), "raw value leaked: {out}");
            assert!(!out.contains("SYS"), "raw value leaked: {out}");
            assert!(out.starts_with("aichat -f "), "out: {out}");

            // The substituted tokens are paths to files with the right content.
            let path_q = out.split_whitespace().last().unwrap();
            assert!(
                std::fs::read_to_string(path_q).unwrap() == question,
                "question file content"
            );
            let path_p = out.split_whitespace().nth(2).unwrap();
            assert_eq!(
                std::fs::read_to_string(path_p).unwrap(),
                prompt,
                "prompt file content"
            );
            drop(files);
            assert!(!std::path::Path::new(path_q).exists(), "temp file leaked");
            assert!(!std::path::Path::new(path_p).exists(), "temp file leaked");

            // Both placeholders at once produce two distinct files.
            let (files, out, had) = apply_placeholders("{prompt} {question}", "SYS", "q").unwrap();
            assert!(had);
            let tokens: Vec<_> = out.split_whitespace().collect();
            assert_eq!(tokens.len(), 2);
            assert_ne!(tokens[0], tokens[1]);
            assert_eq!(files.len(), 2);
            drop(files);

            // No placeholder -> line returned verbatim, no files created.
            let plain = r#"aichat --prompt hi"#;
            let (files, same, had) = apply_placeholders(plain, "x", "y").unwrap();
            assert!(!had);
            assert_eq!(same, plain);
            assert!(files.len() == 0);
        }

        /// Model output (a db query, a reply) must never reach the shell as
        /// syntax: it used to be pasted into the `sh -c` / `cmd /C` line.
        /// Now only a generated file path is substituted; the text lives in a
        /// file the CLI reads as data.
        #[test]
        fn placeholder_values_never_become_shell_syntax() {
            for hostile in [
                "$(touch /tmp/termrs-pwned)",
                "`touch /tmp/termrs-pwned`",
                "x & calc",
                "x; rm -rf ~",
                "x'\" quoted",
            ] {
                let (files, out, _) = apply_placeholders("ai -p {question}", "", hostile).unwrap();
                for needle in ["touch", "calc", "rm -rf", hostile] {
                    assert!(!out.contains(needle), "{hostile:?} leaked into {out:?}");
                }
                // The value is preserved verbatim as file data.
                let path = out.split_whitespace().last().unwrap();
                assert_eq!(std::fs::read_to_string(path).unwrap(), hostile);
                drop(files);
            }
        }

        /// End to end: the question still reaches the CLI, through the file.
        #[test]
        fn placeholder_value_arrives_through_file() {
            // `type` on Windows, `cat` elsewhere: print the substituted file.
            let reader = if cfg!(windows) { "type" } else { "cat" };
            let cmd = format!("{reader} {{question}}");
            let out = run(&cmd, "", "termrs file probe").unwrap();
            assert!(out.contains("termrs file probe"), "out: {out}");
            // Shell metacharacters in the value are data, not syntax.
            let out = run(&cmd, "", "a & b").unwrap();
            assert!(out.contains("a & b"), "out: {out}");
        }

        /// The help probe runs `<tool> --help`, so a path or a flag is refused
        /// instead of being executed (`./deploy.sh` used to run).
        #[test]
        fn help_probe_refuses_paths_and_flags() {
            let dir = std::env::temp_dir().join(format!(
                "termrs-aihelp-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let marker = dir.join("executed");
            let script = dir.join(if cfg!(windows) { "evil.cmd" } else { "evil.sh" });
            let body = if cfg!(windows) {
                format!("@echo off\r\necho ran> \"{}\"\r\n", marker.display())
            } else {
                format!("#!/bin/sh\ntouch '{}'\n", marker.display())
            };
            std::fs::write(&script, body).unwrap();
            let out = help_probe(&script.to_string_lossy());
            assert!(out.contains("REFUSED"), "out: {out}");
            assert!(!marker.exists(), "the script was executed");
            assert!(help_probe("-rf").contains("REFUSED"));
            assert!(!valid_tool_name("./deploy.sh"));
            assert!(!valid_tool_name("tools/x"));
            assert!(!valid_tool_name(r"C:\x.exe"));
            assert!(!valid_tool_name("--version"));
            assert!(valid_tool_name("cargo") && valid_tool_name("g++"));
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// Placeholder values are flattened so they cannot break the command line.
        #[test]
        fn placeholder_is_single_line() {
            let multi = "You are a shell assistant.\n\nlist hidden files\n";
            assert_eq!(
                flatten(multi),
                "You are a shell assistant. list hidden files"
            );
        }

        /// A two-word program (`llama cli`) is left alone.
        #[test]
        fn keeps_two_word_program() {
            let line =
                r#"llama cli -m "C:\Users\me\AppData\Local\llmfit\models\x.gguf" -p hi -st"#;
            assert_eq!(fix_program_path(line), line);
        }

        #[test]
        fn splits_quoted_arguments() {
            assert_eq!(split_quoted("llm -m gpt"), vec!["llm", "-m", "gpt"]);
            assert_eq!(
                split_quoted(r#""C:\a b\tool.exe" --flag"#),
                vec![r#"C:\a b\tool.exe"#, "--flag"]
            );
            assert_eq!(split_quoted("  spaced   out  "), vec!["spaced", "out"]);
        }

        /// An unquoted program path containing spaces is quoted when the file
        /// exists (Windows home paths like `PC MASTER RACE`).
        #[test]
        fn quotes_unquoted_program_path_with_spaces() {
            let dir = std::env::temp_dir().join(format!("termrs ai {}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let exe = dir.join("tool.exe");
            std::fs::write(&exe, b"x").unwrap();
            let line = format!("{} run llama3", exe.display());
            let fixed = fix_program_path(&line);
            assert_eq!(fixed, format!("\"{}\" run llama3", exe.display()));
            // Already-quoted lines are returned verbatim.
            let quoted = format!("\"{}\" run", exe.display());
            assert_eq!(fix_program_path(&quoted), quoted);
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// Shell syntax is preserved verbatim (regression: split+requote mangled
        /// `(c "a b")` into `(c "a b)"`).
        #[test]
        fn preserves_shell_syntax() {
            let line = r#"for %i in (c "a b") do @echo [%i]"#;
            assert_eq!(fix_program_path(line), line);
        }

        /// The `answer` fence is the final command, even with prose around it.
        #[test]
        fn answer_fence_is_final() {
            let a = "Let me check.\n```answer\ngit status\n```\nRun it.";
            assert_eq!(answer_fence(a), Some("git status".into()));
            assert_eq!(extract_command(a), "git status");
            assert!(matches!(
                parse_probe(a),
                Probe::Answer(ref c) if c == "git status"
            ));
        }

        /// The command may sit on the SAME line as the ```answer tag, exactly as
        /// the prompt example shows ("```answer <command> ```"). Small local
        /// models copy that shape instead of opening a new line.
        #[test]
        fn answer_fence_accepts_same_line_command() {
            let a = "```answer dir\n```";
            assert_eq!(answer_fence(a), Some("dir".into()));
            assert_eq!(extract_command(a), "dir");
            assert!(matches!(parse_probe(a), Probe::Answer(ref c) if c == "dir"));
            // Optional colon and surrounding prose still work.
            assert_eq!(
                answer_fence("Here:\n```answer: git status\n```\nrun it"),
                Some("git status".into())
            );
            // Not an `answer` tag: leave it to the other extractors.
            assert_eq!(answer_fence("```answers nope\n```"), None);
        }

        /// llama.cpp echoes `> <prompt>` to stdout, and the prompt embeds JSON
        /// examples. The echo must be dropped or the parser mistakes the example
        /// query (`{'action':'db',...}`) for the model's reply.
        #[test]
        fn prompt_echo_never_shadows_the_answer() {
            let fence = "> Use {'action':'db','query':'<keywords>','limit':10} first.\n\
                         ```answer dir\n```\nExiting...";
            assert_eq!(strip_prompt_echo(fence), "```answer dir\n```\nExiting...");
            assert_eq!(parse_probe(fence), Probe::Answer("dir".into()));
            assert_eq!(extract_command(fence), "dir");

            let json = "> Use {'action':'db','query':'<keywords>'} if needed.\n\
                        {'action':'answer','command':'dir'}\nExiting...";
            assert_eq!(parse_probe(json), Probe::Answer("dir".into()));
            assert_eq!(extract_command(json), "dir");
        }

        /// Visible reasoning can repeat the prompt's JSON examples; it must be
        /// dropped so the real answer (fence or JSON) is the one parsed.
        #[test]
        fn reasoning_block_never_shadows_the_answer() {
            assert_eq!(
                strip_reasoning("[Start thinking]\nx[End thinking]\ny"),
                "\ny"
            );
            let fence = "[Start thinking]\nI would use {'action':'db','query':'x'}\n\
                         [End thinking]\n\n```answer dir\n```\nExiting...";
            assert_eq!(parse_probe(fence), Probe::Answer("dir".into()));
            assert_eq!(extract_command(fence), "dir");

            let json = "[Start thinking]\nexample {'action':'db','query':'x'}\n\
                        [End thinking]\n{'action':'answer','command':'dir'}";
            assert_eq!(parse_probe(json), Probe::Answer("dir".into()));
            assert_eq!(extract_command(json), "dir");

            // A closing marker with no opening: preceding text is reasoning.
            let leaked = "noise {'action':'db','query':'x'}\n[End thinking]\n\
                          ```answer dir\n```";
            assert_eq!(parse_probe(leaked), Probe::Answer("dir".into()));

            // Unclosed block: the opening marker is dropped, answer still wins.
            let unclosed =
                "[Start thinking]\n{'action':'db','query':'x'}\n```answer dir\n```";
            assert_eq!(parse_probe(unclosed), Probe::Answer("dir".into()));
        }

        /// `which` / `help` / `answer` JSON probes classify correctly, including
        /// inside fences; bare `exec` of a real command is denied, help-style
        /// `exec` is honoured as `help`.
        #[test]
        fn parses_json_probes() {
            assert!(matches!(
                parse_probe(r#"{"action":"which","tools":["fd","nope-xyz"]}"#),
                Probe::Which(ref t) if t == &vec!["fd".to_string(), "nope-xyz".to_string()]
            ));
            assert!(matches!(
                parse_probe("```json\n{\"action\":\"help\",\"tool\":\"diskpart\"}\n```"),
                Probe::Help { ref tool } if tool == "diskpart"
            ));
            assert!(matches!(
                parse_probe(r#"{"action":"exec","command":"fd --help"}"#),
                Probe::Help { ref tool } if tool == "fd"
            ));
            assert!(matches!(
                parse_probe(r#"{"action":"exec","command":"dir /b /s"}"#),
                Probe::Denied
            ));
            assert!(matches!(
                parse_probe(r#"{"action":"run","command":"diskpart"}"#),
                Probe::Denied
            ));
            assert!(matches!(
                parse_probe(r#"{"action":"answer","command":"git status"}"#),
                Probe::Answer(ref c) if c == "git status"
            ));
            // Bare keys without "action" also work.
            assert!(matches!(
                parse_probe(r#"{"which":["rg"]}"#),
                Probe::Which(_)
            ));
            assert!(matches!(
                parse_probe(r#"{"help":"diskpart"}"#),
                Probe::Help { ref tool } if tool == "diskpart"
            ));
            // Plain prose stays legacy.
            assert_eq!(parse_probe("just run ls -la"), Probe::Legacy);
        }

        /// PATH lookup finds the running shell and misses nonsense names.
        #[test]
        fn which_finds_shell_and_misses_unknown() {
            let shell = if cfg!(windows) { "cmd" } else { "sh" };
            assert!(
                which_tool(shell).is_some(),
                "expected {shell} on PATH"
            );
            assert_eq!(which_tool("definitely-not-a-tool-xyz"), None);
            assert_eq!(which_tool(""), None);
            let report = which_report(&[shell.into(), "definitely-not-a-tool-xyz".into()]);
            assert!(report.contains("FOUND"), "report: {report}");
            assert!(report.contains("MISSING"), "report: {report}");
        }

        /// Help probes read usage text without executing the tool; bad names
        /// and missing tools are refused reported as text, never run.
        #[test]
        fn help_probe_reads_usage_without_executing() {
            // `cmd /?` documents the shell itself: must contain EXIT + help text.
            let out = help_probe("cmd");
            assert!(out.contains("EXIT"), "out: {out}");
            // Missing tools are reported, not run.
            let missing = help_probe("definitely-not-a-tool-xyz");
            assert!(missing.contains("MISSING"), "out: {missing}");
            // Shell metacharacters never reach the shell: only the first token
            // is ever used, so `& del ...` is dropped (help for `dir` instead).
            let chopped = help_probe("dir & del C:\\");
            assert!(chopped.contains("[dir /?]"), "out: {chopped}");
            // A metacharacter INSIDE the single token is refused outright.
            let evil = help_probe("di&r");
            assert!(evil.contains("REFUSED"), "out: {evil}");
            let empty = help_probe("   ");
            assert!(empty.contains("REFUSED"), "out: {empty}");
            assert!(truncate("abcdef", 3).contains("truncated"));
            assert_eq!(truncate("ab", 10), "ab");
        }

        /// Target-shell detection: empty config on Windows means cmd.exe, and
        /// the directive outlaws the PowerShell/cmd mix-up both ways.
        #[test]
        fn shell_identity_names_cmd_and_bans_mixups() {
            assert_eq!(effective_shell(""), if cfg!(windows) { "cmd.exe".to_string() } else { std::env::var("SHELL").unwrap_or_else(|_| "sh".into()) });
            assert_eq!(effective_shell("pwsh.exe"), "pwsh.exe");
            assert_eq!(shell_family("cmd.exe"), ShellFamily::Cmd);
            assert_eq!(shell_family("C:\\Windows\\System32\\cmd.exe"), ShellFamily::Cmd);
            assert_eq!(shell_family("powershell.exe"), ShellFamily::Powershell);
            assert_eq!(shell_family("pwsh"), ShellFamily::Powershell);
            assert_eq!(shell_family("/bin/bash"), ShellFamily::Posix);
            let cmd = shell_directive("cmd.exe");
            assert!(cmd.contains("cmd.exe") && cmd.contains("PowerShell"), "cmd: {cmd}");
            assert!(cmd.contains("NEVER"), "cmd: {cmd}");
            let ps = shell_directive("powershell");
            assert!(ps.contains("PowerShell") && ps.contains("NEVER"), "ps: {ps}");
        }

        /// Exact query repeats are detected so the loop nudges instead of
        /// re-running (small models echo the example query every turn).
        #[test]
        fn repeat_queries_are_detected() {
            let mut seen = Vec::new();
            assert!(!already_asked(&mut seen, "db:keywords:10".into()));
            assert!(already_asked(&mut seen, "db:keywords:10".into()));
            assert!(!already_asked(&mut seen, "db:other:10".into()));
            assert!(REPEAT_NUDGE.contains("already asked"));
        }

        /// End-to-end: a bare `exec` is denied (never run) and the loop continues
        /// to the final answer. The fake answers differently depending on whether
        /// turn 1 came back REFUSED (denied) or EXIT (executed).
        #[test]
        fn denied_exec_never_runs() {
            #[cfg(windows)]
            let fake = "findstr \"REFUSED\" >nul && (echo ```answer & echo final-after-deny & echo ```) || (findstr \"RESULT\" >nul && (echo ```answer & echo should-not-happen & echo ```) || (echo {\"action\":\"exec\",\"command\":\"hostname\"}))";
            #[cfg(not(windows))]
            let fake = "if grep -q 'REFUSED'; then { echo '```answer'; echo 'final-after-deny'; echo '```'; } elif grep -q 'RESULT'; then { echo '```answer'; echo 'should-not-happen'; echo '```'; } else echo '{\"action\":\"exec\",\"command\":\"hostname\"}'; fi";
            let out = run(fake, "Goal: make a command.", "q").unwrap();
            assert_eq!(out, "final-after-deny");
        }

        /// End-to-end agentic loop: a fake AI CLI that first probes `which`,
        /// then answers. The probe result is fed back and the final command wins.
        ///
        /// The fake reads the conversation on stdin: turn 1 has no TOOL RESULT,
        /// so it prints a probe; turn 2 sees the fed-back result and answers.
        #[test]
        fn agentic_loop_feeds_probe_back_to_answer() {
            #[cfg(windows)]
            let fake = "findstr \"TOOL RESULT\" >nul && (echo ```answer & echo echo hello-agentic & echo ```) || (echo {\"action\":\"which\",\"tools\":[\"cmd\"]})";
            #[cfg(not(windows))]
            let fake = "grep -q 'TOOL RESULT' && { echo '```answer'; echo 'echo hello-agentic'; echo '```'; } || echo '{\"action\":\"which\",\"tools\":[\"sh\"]}'";
            let out = run(fake, "sys", "do the thing").unwrap();
            assert_eq!(out, "echo hello-agentic");
        }

        /// The `{prompt}` substitution rewrites `"` to `'` (shell quoting), so
        /// the model sees single-quoted examples and mimics them back. Those
        /// must still parse as probes.
        #[test]
        fn parses_single_quoted_probes() {
            assert!(matches!(
                parse_probe("{'action':'which','tools':['fd']}"),
                Probe::Which(ref t) if t == &vec!["fd".to_string()]
            ));
            assert!(matches!(
                parse_probe("{'action':'exec','command':'fd --help'}"),
                Probe::Help { ref tool } if tool == "fd"
            ));
            assert!(matches!(
                parse_probe("{'action':'exec','command':'dir /b /s'}"),
                Probe::Denied
            ));
            assert!(matches!(
                parse_probe("{'action':'answer','command':'git status'}"),
                Probe::Answer(ref c) if c == "git status"
            ));
        }

        /// A failing AI CLI reports its stdout (where small local models put the
        /// reason), not just stderr, plus the exit code.
        #[test]
        fn failure_error_includes_stdout_and_exit_code() {
            let err = run("echo boom-stdout-xyz && exit 1", "", "q").unwrap_err();
            assert!(err.contains("boom-stdout-xyz"), "err: {err}");
            assert!(err.contains("exit 1"), "err: {err}");
        }

        /// A lead-in that already teaches the query protocol is not doubled;
        /// a plain one gets the goal-first protocol appended. The first prompt
        /// states the goal and the DB size, never the commands themselves.
        #[test]
        fn system_prompt_skips_duplicate_protocol() {
            let aware = r#"Goal: make a command. Use {"action":"which"} and {"action":"db"} queries."#;
            let sys = build_system(aware, 3);
            assert!(
                !sys.contains("ONE JSON object"),
                "protocol duplicated: {sys}"
            );
            assert!(sys.contains("Environment:"), "sys: {sys}");
            assert!(sys.contains("3 saved command(s)"), "sys: {sys}");
            // Full command text is never in the first prompt.
            assert!(!sys.contains("wsl w3m"), "sys: {sys}");
            let sys2 = build_system("You are a shell assistant.", 0);
            assert!(sys2.contains("ONE JSON object"), "sys: {sys2}");
            assert!(!sys2.contains("saved command(s)"), "sys: {sys2}");
        }

        /// `db` queries classify correctly: action names, aliases, `limit`
        /// extraction (including `"limit": 100`), bare keys, single quotes.
        #[test]
        fn parses_db_probes() {
            assert!(matches!(
                parse_probe(r#"{"action":"db","query":"git log","limit":5}"#),
                Probe::Db { query, limit } if query == "git log" && limit == 5
            ));
            // Aliases for the action and the query/limit keys.
            assert!(matches!(
                parse_probe(r#"{"action":"search","q":"w3m","limit":100}"#),
                Probe::Db { query, limit } if query == "w3m" && limit == 100
            ));
            // Missing limit defaults; huge limits clamp to MAX_DB_LIMIT.
            assert!(matches!(
                parse_probe(r#"{"action":"db","query":"x"}"#),
                Probe::Db { limit, .. } if limit == DEFAULT_DB_LIMIT
            ));
            assert!(matches!(
                parse_probe(r#"{"action":"db","query":"x","limit":9999}"#),
                Probe::Db { limit, .. } if limit == MAX_DB_LIMIT
            ));
            // Bare keys without "action".
            assert!(matches!(
                parse_probe(r#"{"db":"git status"}"#),
                Probe::Db { query, .. } if query == "git status"
            ));
            // Single-quoted (the `{prompt}` substitution mangles quotes).
            assert!(matches!(
                parse_probe("{'action':'db','query':'cargo','limit':3}"),
                Probe::Db { query, limit } if query == "cargo" && limit == 3
            ));
        }

        /// DB search: all query words must match, most-used first, honours limit.
        #[test]
        fn db_search_filters_orders_and_limits() {
            use crate::commands_db::SavedCommand;
            let saved = vec![
                SavedCommand { id: 1, command: "git status".into(), comment: "tree".into(), tags: "git".into(), uses: 1 },
                SavedCommand { id: 2, command: "git log --oneline".into(), comment: "history".into(), tags: "git".into(), uses: 9 },
                SavedCommand { id: 3, command: "cargo run -q".into(), comment: "run silently".into(), tags: "rust".into(), uses: 5 },
            ];
            // Both words must match somewhere across command/comment/tags.
            let hits = search_saved(&saved, "git history", 10);
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].id, 2);
            // Empty query lists most-used first.
            let hits = search_saved(&saved, "", 10);
            assert_eq!(hits.iter().map(|c| c.id).collect::<Vec<_>>(), vec![2, 3, 1]);
            // Limit truncates; counts ignore it.
            let hits = search_saved(&saved, "git", 1);
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].id, 2);
            assert_eq!(count_saved_matches(&saved, "git"), 2);
            assert_eq!(count_saved_matches(&saved, ""), 3);
            // Rendered rows carry id, uses, command and comment.
            let text = format_saved(&search_saved(&saved, "cargo", 10));
            assert!(text.contains("cargo run -q") && text.contains("run silently"), "text: {text}");
            assert!(format_saved(&search_saved(&saved, "nope-xyz", 10)).contains("no saved commands match"));
        }

        /// The per-turn timeout kills a hung AI CLI instead of wedging the
        /// worker; the default budget is 60s.
        #[test]
        fn ai_timeout_kills_hung_cli() {
            assert_eq!(DEFAULT_AI_TIMEOUT, std::time::Duration::from_secs(60));
            // Sleeps ~3-5s; the 1s budget must kill it first.
            #[cfg(windows)]
            let hang = "ping -n 4 127.0.0.1 >nul";
            #[cfg(not(windows))]
            let hang = "sleep 5";
            let err = run_full(hang, "", "q", &[], std::time::Duration::from_secs(1)).unwrap_err();
            assert!(err.contains("timed out after 1s"), "err: {err}");
        }

        /// End-to-end: a fake AI CLI queries the db first, then answers from the
        /// fed-back rows. Only matching rows cross into the conversation.
        #[test]
        fn agentic_loop_queries_db_then_answers() {
            use crate::commands_db::SavedCommand;
            let saved = vec![
                SavedCommand { id: 7, command: "wsl w3m {url}".into(), comment: "web in terminal".into(), tags: "web".into(), uses: 4 },
            ];
            #[cfg(windows)]
            let fake = "findstr \"RESULT\" >nul && (echo ```answer & echo wsl w3m https://example.com & echo ```) || (echo {\"action\":\"db\",\"query\":\"w3m\"})";
            #[cfg(not(windows))]
            let fake = "grep -q 'RESULT' && { echo '```answer'; echo 'wsl w3m https://example.com'; echo '```'; } || echo '{\"action\":\"db\",\"query\":\"w3m\"}'";
            let out = run_with_db(fake, "Goal: make a command.", "browse the web", &saved).unwrap();
            assert_eq!(out, "wsl w3m https://example.com");
        }

        /// ASCII folding transliterates punctuation and letters; plain ASCII
        /// passes through untouched.
        #[test]
        fn fold_to_ascii_transliterates() {
            assert_eq!(fold_to_ascii("a — b"), "a -- b");
            assert_eq!(fold_to_ascii("Grüße"), "Grusse");
            assert_eq!(fold_to_ascii("plain ascii 123"), "plain ascii 123");
            assert_ne!(fold_to_ascii("lead with — dash"), "lead with — dash");
        }

        /// Crash signature: OS exception + zero output. Normal failures
        /// (exit 1, partial output) never trigger the folded retry.
        #[test]
        fn startup_crash_detected() {
            #[cfg(windows)]
            {
                use std::os::windows::process::ExitStatusExt;
                let crashed = std::process::ExitStatus::from_raw(0xC0000409);
                assert!(looks_like_startup_crash(&Some(crashed), b"", b""));
                assert!(!looks_like_startup_crash(&Some(crashed), b"partial", b""));
                assert!(!looks_like_startup_crash(&Some(crashed), b"", b"nope"));
                let failed = std::process::ExitStatus::from_raw(1);
                assert!(!looks_like_startup_crash(&Some(failed), b"", b""));
                assert!(!looks_like_startup_crash(&None, b"", b""));
            }
            #[cfg(not(windows))]
            {
                use std::os::unix::process::ExitStatusExt;
                let ok = std::process::ExitStatus::from_raw(0);
                assert!(!looks_like_startup_crash(&Some(ok), b"", b""));
                let failed = std::process::ExitStatus::from_raw(1 << 8); // exit(1)
                assert!(!looks_like_startup_crash(&Some(failed), b"", b""));
            }
        }

        /// End-to-end: a startup crash (exception, no output) retries once with
        /// an ASCII-folded prompt instead of failing. First turn crashes, the
        /// folded retry answers.
        #[test]
        fn startup_crash_retries_with_folded_prompt() {
            let flag = std::env::temp_dir().join(format!(
                "termrs-fold-retry-{}-{}.flag",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let _ = std::fs::remove_file(&flag);
            let flag_s = flag.display().to_string();
            #[cfg(windows)]
            let fake = format!(
                "if exist \"{flag_s}\" (echo ```answer & echo recovered-after-fold & echo ```) else (echo x > \"{flag_s}\" & exit 3221226505)"
            );
            #[cfg(not(windows))]
            let fake = format!(
                "if [ -f '{flag_s}' ]; then echo '```answer'; echo 'recovered-after-fold'; echo '```'; else touch '{flag_s}'; kill -11 $$; fi"
            );
            // Non-ASCII lead so the folded retry actually differs (else no retry).
            let out = run_full(
                &fake,
                "lead with — dash",
                "q",
                &[],
                std::time::Duration::from_secs(30),
            )
            .unwrap();
            assert_eq!(out, "recovered-after-fold");
            let _ = std::fs::remove_file(&flag);
        }
}

mod ipc_tests {
//! IPC transport tests. These start the real pipe/socket server but never
//! touch the app, so they run without a window.

    #![allow(unused_imports)]
    use crate::ipc::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::path::{Path, PathBuf};
    use std::time::Duration;
    use crossbeam_channel::{Receiver, Sender};
    use serde::{Deserialize, Serialize};
    use crate::ipc::*;

    #[test]
    fn client_discovers_started_server_and_gets_its_reply() {
        let server = start_server();
        // A command the server itself rejects: it never waits on the app, so
        // this exercises registration + connect + request/response end to end.
        let resp = send_request(&Request {
            cmd: "definitely-not-a-command".into(),
            args: Vec::new(),
            dir: None,
        })
        .expect("client should reach the server that just started");
        assert!(!resp.ok);
        let err = resp.error.unwrap_or_default();
        assert!(err.contains("unknown cmd"), "unexpected response: {err}");
        drop(server);
    }

    /// In-memory duplex stream: reads come from `input`, writes land in `output`.
    struct Duplex {
        input: std::io::Cursor<Vec<u8>>,
        output: Vec<u8>,
    }

    impl Duplex {
        fn new(input: Vec<u8>) -> Self {
            Self { input: std::io::Cursor::new(input), output: Vec::new() }
        }
        fn reply(&self) -> String {
            String::from_utf8_lossy(&self.output).into_owned()
        }
    }

    impl Read for Duplex {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.input.read(buf)
        }
    }

    impl Write for Duplex {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.output.write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn request_line(cmd: &str) -> Vec<u8> {
        let req = Request { cmd: cmd.into(), args: vec!["echo".into()], dir: None };
        let mut line = serde_json::to_vec(&req).expect("serialize");
        line.push(b'\n');
        line
    }

    /// A request line past the cap is cut off and rejected, not buffered whole.
    #[test]
    fn oversized_request_line_is_rejected() {
        let (call_tx, _call_rx) = crossbeam_channel::unbounded::<IpcCall>();
        let mut stream = Duplex::new(vec![b'x'; 2 * 1024 * 1024]);
        serve_connection(&mut stream, &call_tx);
        assert!(stream.reply().contains("bad request"), "{}", stream.reply());
    }

    /// An empty connection (client closed without sending) writes nothing.
    #[test]
    fn empty_connection_gets_no_reply() {
        let (call_tx, _call_rx) = crossbeam_channel::unbounded::<IpcCall>();
        let mut stream = Duplex::new(Vec::new());
        serve_connection(&mut stream, &call_tx);
        assert!(stream.output.is_empty());
    }

    /// Two clients in flight at once each get the answer to their own request.
    /// With one shared response channel the fast `split-pane` answer could be
    /// consumed by the slower `list` client.
    #[test]
    fn concurrent_clients_get_their_own_reply() {
        let (call_tx, call_rx) = crossbeam_channel::unbounded::<IpcCall>();
        // Stand-in for the app: `list` is slow, `split-pane` instant.
        std::thread::spawn(move || {
            while let Ok(call) = call_rx.recv() {
                let reply = call.reply;
                match call.cmd {
                    IpcCommand::ListPanes => {
                        std::thread::spawn(move || {
                            std::thread::sleep(Duration::from_millis(300));
                            let resp = Response { ok: true, pane_id: None, panes: Some(Vec::new()), error: None };
                            if let Err(e) = reply.send(resp) {
                                panic!("list reply: {e}");
                            }
                        });
                    }
                    IpcCommand::SplitPane { .. } => {
                        let resp = Response { ok: true, pane_id: Some(7), panes: None, error: None };
                        if let Err(e) = reply.send(resp) {
                            panic!("split reply: {e}");
                        }
                    }
                }
            }
        });

        let list_tx = call_tx.clone();
        let list = std::thread::spawn(move || {
            let mut s = Duplex::new(request_line("list"));
            serve_connection(&mut s, &list_tx);
            s.reply()
        });
        std::thread::sleep(Duration::from_millis(50));
        let mut split = Duplex::new(request_line("split-pane"));
        serve_connection(&mut split, &call_tx);

        let list_reply = list.join().expect("list handler");
        assert!(split.reply().contains("\"pane_id\":7"), "split got: {}", split.reply());
        assert!(list_reply.contains("\"panes\":[]"), "list got: {list_reply}");
        assert!(!list_reply.contains("pane_id"), "list got split's reply: {list_reply}");
    }
}

mod profile_tests {
    use crate::app::{App, WsAction};
    use crate::keys::Mods;
    use crate::config::{Config, Startup};

    #[test]
    fn names_that_escape_the_folder_are_refused() {
        let dir = std::path::Path::new("p");
        for bad in ["", "..", ".x", "a/b", "a\\b", "c:x", "q?"] {
            assert!(crate::profiles::path(dir, bad).is_err(), "{bad:?}");
        }
        assert!(crate::profiles::path(dir, "my work").is_ok());
    }

    #[test]
    fn save_load_remove_round_trip() {
        let _guard = crate::pty::lock_pty_tests();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (wake, _rx) = crossbeam_channel::unbounded::<()>();
        let dir = std::env::temp_dir().join(format!("termrs-test-profile-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = Config {
            source: Some(dir.join("config.toml")),
            startup: vec![Startup {
                workspace: String::new(),
                pane: 1,
                command: "echo hi".into(),
                enter: false,
            }],
            ..Config::default()
        };
        let mut app = App::new(
            cfg,
            Some(dir.join("layout.toml")),
            rt.handle(),
            &wake,
            None,
            None,
            false,
        )
        .expect("app boots");
        app.new_workspace();
        app.save_profile("two");
        assert_eq!(crate::profiles::list(&dir.join("profiles")), ["two"]);
        let saved = crate::profiles::load(&dir.join("profiles/two.toml")).unwrap();
        assert_eq!(saved.workspaces.len(), 2);
        assert_eq!(saved.startup[0].command, "echo hi");

        app.close_current_workspace();
        assert_eq!(app.workspaces.len(), 1);
        app.apply_menu_action(WsAction::LoadProfile("two".into()));
        assert_eq!(app.workspaces.len(), 2, "{}", app.status);
        assert_eq!(app.current, 0);

        // Click through Profiles > Load > two where the widget draws them.
        let click_text = |app: &mut App, text: &str| {
            use ratatui::widgets::StatefulWidget;
            let area = ratatui::layout::Rect::new(0, 0, 160, 40);
            let mut buf = ratatui::buffer::Buffer::empty(area);
            app.sync_menu();
            tui_menu::Menu::new().render(area, &mut buf, app.menu_mut());
            let (x, y) = (0..area.height)
                .find_map(|y| {
                    let line: String = (0..area.width).map(|x| buf[(x, y)].symbol()).collect();
                    let at = line.find(text)?;
                    Some((line[..at].chars().count() as u16, y))
                })
                .unwrap_or_else(|| panic!("{text:?} is not drawn"));
            app.mouse_button(x, y, crate::mouse::MouseButton::Left, true, Mods::empty());
        };
        app.close_current_workspace();
        click_text(&mut app, "Profiles");
        click_text(&mut app, "Load");
        click_text(&mut app, "two");
        assert_eq!(app.workspaces.len(), 2, "{}", app.status);
        assert!(!app.menu_open);

        app.apply_menu_action(WsAction::RemoveProfile("two".into()));
        assert!(crate::profiles::list(&dir.join("profiles")).is_empty());
        for w in &mut app.workspaces {
            w.kill_all();
        }
        let _ = std::fs::remove_dir_all(&dir);
        rt.shutdown_background();
    }
}

mod theme_picker_tests {
    use crate::config::Theme;
    use crate::keys::{Key, KeyKind, KeyPress, Mods};
    use crate::theme_picker::{ThemeAction, ThemePicker};

    fn press(p: &mut ThemePicker, key: Key, mods: Mods) -> ThemeAction {
        p.handle_key(&KeyPress {
            key,
            mods,
            text: None,
            kind: KeyKind::Press,
        })
    }

    #[test]
    fn only_edited_colors_change() {
        let mut theme = Theme {
            foreground: "#ABCDEF".into(),
            accent: "#102030".into(),
            ..Theme::default()
        };
        let mut p = ThemePicker::new(theme.resolve());
        press(&mut p, Key::Tab, Mods::empty()); // background #101014
        press(&mut p, Key::Right, Mods::SHIFT);
        press(&mut p, Key::Tab, Mods::empty());
        press(&mut p, Key::Tab, Mods::empty()); // accent
        press(&mut p, Key::Delete, Mods::empty());
        assert_eq!(press(&mut p, Key::Enter, Mods::empty()), ThemeAction::Save);
        p.apply(&mut theme);
        assert_eq!(theme.foreground, "#ABCDEF");
        assert_eq!(theme.background, "#201014");
        assert_eq!(theme.cursor, "");
        assert_eq!(theme.accent, "");
    }

    #[test]
    fn palette_to_saved_config() {
        let _guard = crate::pty::lock_pty_tests();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (wake, _rx) = crossbeam_channel::unbounded::<()>();
        let dir = std::env::temp_dir().join(format!("termrs-test-theme-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[theme]\n# keep me\nforeground = \"#000000\"\n").unwrap();
        let cfg = crate::config::Config {
            source: Some(path.clone()),
            ..Default::default()
        };
        let mut app = crate::app::App::new(
            cfg,
            Some(dir.join("layout.toml")),
            rt.handle(),
            &wake,
            None,
            None,
            false,
        )
        .expect("app boots");
        let send = |app: &mut crate::app::App, key, mods| {
            app.handle_key(KeyPress {
                key,
                mods,
                text: None,
                kind: KeyKind::Press,
            });
        };
        send(&mut app, Key::Char('p'), Mods::CONTROL);
        for c in "theme".chars() {
            send(&mut app, Key::Char(c), Mods::empty());
        }
        send(&mut app, Key::Enter, Mods::empty());
        assert!(app.theme_picker.is_some(), "palette opens the picker");

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 40)).unwrap();
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let drawn: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        for text in ["foreground", "accent", "auto", "sample text"] {
            assert!(drawn.contains(text), "{text:?} is not drawn");
        }

        send(&mut app, Key::Right, Mods::SHIFT);
        send(&mut app, Key::Enter, Mods::empty());
        assert!(app.theme_picker.is_none());
        assert_eq!(app.theme_colors().fg, [0xec, 0xdc, 0xdc]);
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("# keep me"), "{saved}");
        assert!(saved.contains("foreground = \"#ecdcdc\""), "{saved}");
        for w in &mut app.workspaces {
            w.kill_all();
        }
        let _ = std::fs::remove_dir_all(&dir);
        rt.shutdown_background();
    }

    #[test]
    fn set_key_edits_the_named_section() {
        let text = "[general]\ncursor = 1\n[theme]\n# cursor = 2\n";
        let out = crate::config::set_key(text, "theme", "cursor", "\"#fff\"");
        assert_eq!(out, "[general]\ncursor = 1\n[theme]\ncursor = \"#fff\"\n# cursor = 2\n");
    }
}

mod mcp_tests {
    #![allow(unused_imports)]
    use crate::mcp::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use base64::Engine as _;
    use rust_mcp_axum::{create_axum_server, AxumServerOptions};
    use rust_mcp_sdk::macros::{mcp_tool, JsonSchema};
    use rust_mcp_sdk::mcp_server::{ServerHandler, ToMcpServerHandler};
    use rust_mcp_sdk::schema::schema_utils::CallToolError;
    use rust_mcp_sdk::{tool_box, McpServer};
        use std::sync::atomic::AtomicBool;

        /// POST a JSON-RPC body, returning `(response body, session id)`. The
        /// session id from `initialize` must be echoed on later requests.
        fn post_rpc(url: &str, body: &str, session: Option<&str>) -> (String, Option<String>) {
            let mut req = ureq::post(url)
                .set("Content-Type", "application/json")
                .set("Accept", "application/json, text/event-stream")
                .set("MCP-Protocol-Version", "2025-11-25");
            if let Some(s) = session {
                req = req.set("Mcp-Session-Id", s);
            }
            let resp = req.send_string(body).expect("request had a response");
            let sid = resp.header("mcp-session-id").map(str::to_string);
            (resp.into_string().unwrap_or_default(), sid)
        }

        /// Spawn a stand-in for the UI thread that answers every pane query with
        /// canned data, so the MCP surface can be driven without a real pane.
        fn spawn_responder(
            rx: crossbeam_channel::Receiver<McpQuery>,
            stop: std::sync::Arc<AtomicBool>,
        ) -> std::thread::JoinHandle<()> {
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match rx.recv_timeout(Duration::from_millis(100)) {
                        Ok(q) => {
                            let reply = match q.kind {
                                McpQueryKind::Run(_) | McpQueryKind::Type(_) | McpQueryKind::Key { .. }
                                | McpQueryKind::Interrupt => McpReply::Ok,
                                McpQueryKind::Mouse { button, .. } => {
                                    McpReply::Text(format!("clicked {button:?}"))
                                }
                                McpQueryKind::Drag { button, .. } => {
                                    McpReply::Text(format!("dragged {button:?}"))
                                }
                                McpQueryKind::Screen => McpReply::Text("SCREEN-CONTENT".into()),
                                McpQueryKind::ScreenAnsi => {
                                    McpReply::Text("SCREEN-\x1b[31mRED\x1b[0m".into())
                                }
                                McpQueryKind::Snapshot => McpReply::Text("STILL".into()),
                                McpQueryKind::LastOutput => McpReply::Output {
                                    text: "COMMAND-OUTPUT".into(),
                                    prompts: 1,
                                },
                                McpQueryKind::Screenshot => {
                                    McpReply::Png(vec![0x89, 0x50, 0x4E, 0x47])
                                }
                                McpQueryKind::Info => McpReply::Text("{\"pane_id\":7}".into()),
                            };
                            let _ = q.reply.send(reply);
                        }
                        Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
        }

        /// The server must answer the standard MCP `initialize` handshake over
        /// Streamable HTTP: that is what external clients (opencode, MCP
        /// Inspector) do first, and the 2.x stateless protocol rejected it.
        #[test]
        fn server_answers_initialize_handshake() {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            let (tx, _rx) = crossbeam_channel::unbounded();
            // Port 0 = pick a free one; PaneMcp reports back which it got.
            let server = start_pane_mcp(rt.handle(), tx, 1, 0).expect("server starts");

            let url = format!("http://127.0.0.1:{}/mcp", server.port);
            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "termrs-test", "version": "0.0" }
                }
            })
            .to_string();

            let (text, _session) = post_rpc(&url, &body, None);
            assert!(
                text.contains("serverInfo") && text.contains("protocolVersion"),
                "initialize handshake failed: {text}"
            );

            drop(server);
        }

        /// Full surface: initialize, list tools, then call every tool and check
        /// the canned pane reply comes back through the MCP result.
        #[test]
        fn server_serves_all_tools() {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            let (tx, rx) = crossbeam_channel::unbounded();
            let server = start_pane_mcp(rt.handle(), tx, 7, 0).expect("server starts");
            let url = format!("http://127.0.0.1:{}/mcp", server.port);

            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let responder = spawn_responder(rx, stop.clone());

            // initialize -> session id
            let init = serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": { "name": "termrs-test", "version": "0.0" }
                }
            })
            .to_string();
            let (init_body, session) = post_rpc(&url, &init, None);
            assert!(init_body.contains("serverInfo"), "initialize: {init_body}");
            let session = session.expect("initialize returned a session id");

            // Complete the handshake (notification, no id).
            let ready = serde_json::json!({
                "jsonrpc": "2.0", "method": "notifications/initialized"
            })
            .to_string();
            let _ = post_rpc(&url, &ready, Some(&session));

            // tools/list -> all tools.
            let list = serde_json::json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}
            })
            .to_string();
            let (list_body, _) = post_rpc(&url, &list, Some(&session));
            for tool in [
                "termrs_run_command",
                "termrs_press_key",
                "termrs_mouse_click",
                "termrs_mouse_drag",
                "termrs_interrupt",
                "termrs_get_screen",
                "termrs_screenshot",
                "termrs_pane_info",
            ] {
                assert!(list_body.contains(tool), "tools/list missing {tool}: {list_body}");
            }

            // tools/call for each tool; check the mock reply round-trips.
            let call = |id: i64, name: &str, args: serde_json::Value| -> String {
                let body = serde_json::json!({
                    "jsonrpc": "2.0", "id": id, "method": "tools/call",
                    "params": { "name": name, "arguments": args }
                })
                .to_string();
                post_rpc(&url, &body, Some(&session)).0
            };

            let screen = call(3, "termrs_get_screen", serde_json::json!({}));
            assert!(screen.contains("SCREEN-CONTENT"), "get_screen: {screen}");

            let run = call(
                4,
                "termrs_run_command",
                serde_json::json!({ "command": "echo hi" }),
            );
            assert!(run.contains("SCREEN-CONTENT"), "run_command: {run}");

            let key = call(5, "termrs_press_key", serde_json::json!({ "key": "Enter" }));
            assert!(key.contains("key sent"), "press_key: {key}");

            let click = call(
                9,
                "termrs_mouse_click",
                serde_json::json!({ "col": 3, "row": 2, "button": "right" }),
            );
            assert!(click.contains("clicked Right"), "mouse_click: {click}");

            let drag = call(
                10,
                "termrs_mouse_drag",
                serde_json::json!({ "col": 1, "row": 1, "to_col": 5, "to_row": 4 }),
            );
            assert!(drag.contains("dragged Left"), "mouse_drag: {drag}");

            let intr = call(6, "termrs_interrupt", serde_json::json!({}));
            assert!(intr.contains("interrupt sent"), "interrupt: {intr}");

            let shot = call(7, "termrs_screenshot", serde_json::json!({}));
            assert!(shot.contains("image/png"), "screenshot: {shot}");
            // base64 of the PNG magic bytes (mock is a 4-byte PNG).
            assert!(shot.contains("iVBORw"), "screenshot not base64 PNG: {shot}");

            let info = call(8, "termrs_pane_info", serde_json::json!({}));
            assert!(info.contains("pane_id"), "pane_info: {info}");

            stop.store(true, Ordering::Relaxed);
            let _ = responder.join();
            drop(server);
        }

        /// `termrs_run_command` with `wait` returns the command's captured output
        /// as soon as it differs from the output before the command ran.
        #[test]
        fn run_command_wait_returns_output_on_change() {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            let (tx, rx) = crossbeam_channel::unbounded();
            let server = start_pane_mcp(rt.handle(), tx, 7, 0).expect("server starts");
            let url = format!("http://127.0.0.1:{}/mcp", server.port);

            // First output query is the pre-run snapshot; later ones see the change.
            let responder = std::thread::spawn(move || {
                let mut n = 0;
                while let Ok(q) = rx.recv_timeout(Duration::from_millis(5000)) {
                    let reply = match q.kind {
                        McpQueryKind::LastOutput => {
                            n += 1;
                            if n == 1 {
                                McpReply::Output {
                                    text: "BEFORE".into(),
                                    prompts: 1,
                                }
                            } else {
                                McpReply::Output {
                                    text: "AFTER".into(),
                                    prompts: 2,
                                }
                            }
                        }
                        McpQueryKind::Run(_) => McpReply::Ok,
                        _ => McpReply::Ok,
                    };
                    let _ = q.reply.send(reply);
                }
            });

            let init = serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": { "name": "termrs-test", "version": "0.0" }
                }
            })
            .to_string();
            let (_, session) = post_rpc(&url, &init, None);
            let session = session.expect("initialize returned a session id");
            let ready = serde_json::json!({
                "jsonrpc": "2.0", "method": "notifications/initialized"
            })
            .to_string();
            let _ = post_rpc(&url, &ready, Some(&session));

            let body = serde_json::json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {
                    "name": "termrs_run_command",
                    "arguments": {
                        "command": "echo hi",
                        "wait": true,
                        "timeout_ms": 5000,
                        "interval_ms": 50
                    }
                }
            })
            .to_string();
            let (resp, _) = post_rpc(&url, &body, Some(&session));
            assert!(resp.contains("AFTER"), "run_command wait change: {resp}");

            drop(server);
            let _ = responder.join();
        }

        /// `termrs_run_command` with `wait` times out with an error when the output
        /// never changes (mock always returns the same text).
        #[test]
        fn run_command_wait_times_out_when_unchanged() {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            let (tx, rx) = crossbeam_channel::unbounded();
            let server = start_pane_mcp(rt.handle(), tx, 7, 0).expect("server starts");
            let url = format!("http://127.0.0.1:{}/mcp", server.port);

            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let responder = spawn_responder(rx, stop.clone());

            let init = serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": { "name": "termrs-test", "version": "0.0" }
                }
            })
            .to_string();
            let (_, session) = post_rpc(&url, &init, None);
            let session = session.expect("initialize returned a session id");
            let ready = serde_json::json!({
                "jsonrpc": "2.0", "method": "notifications/initialized"
            })
            .to_string();
            let _ = post_rpc(&url, &ready, Some(&session));

            let body = serde_json::json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {
                    "name": "termrs_run_command",
                    "arguments": {
                        "command": "echo hi",
                        "wait": true,
                        "timeout_ms": 300,
                        "interval_ms": 50
                    }
                }
            })
            .to_string();
            let (resp, _) = post_rpc(&url, &body, Some(&session));
            assert!(
                resp.contains("timed out") && resp.contains("no new output"),
                "run_command wait timeout: {resp}"
            );

            stop.store(true, Ordering::Relaxed);
            let _ = responder.join();
            drop(server);
        }

        /// `wait_for: "change"` blocks until the screen differs after the input,
        /// and errors when it never does.
        #[test]
        fn press_key_wait_for_change() {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            let (tx, rx) = crossbeam_channel::unbounded();
            let server = start_pane_mcp(rt.handle(), tx, 7, 0).expect("server starts");
            let url = format!("http://127.0.0.1:{}/mcp", server.port);

            // Only the "Down" key changes what the fake screen shows.
            let responder = std::thread::spawn(move || {
                let mut screen = "MENU-1";
                while let Ok(q) = rx.recv_timeout(Duration::from_millis(5000)) {
                    let reply = match q.kind {
                        McpQueryKind::Key { key, .. } => {
                            if key == "Down" {
                                screen = "MENU-2";
                            }
                            McpReply::Ok
                        }
                        McpQueryKind::Snapshot | McpQueryKind::Screen => {
                            McpReply::Text(screen.into())
                        }
                        _ => McpReply::Ok,
                    };
                    let _ = q.reply.send(reply);
                }
            });

            let init = serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": { "name": "termrs-test", "version": "0.0" }
                }
            })
            .to_string();
            let (_, session) = post_rpc(&url, &init, None);
            let session = session.expect("initialize returned a session id");
            let ready = serde_json::json!({
                "jsonrpc": "2.0", "method": "notifications/initialized"
            })
            .to_string();
            let _ = post_rpc(&url, &ready, Some(&session));

            let press = |key: &str| {
                let body = serde_json::json!({
                    "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                    "params": {
                        "name": "termrs_press_key",
                        "arguments": {
                            "key": key,
                            "wait_for": "change",
                            "timeout_ms": 1000,
                            "settle_ms": 100,
                            "interval_ms": 50
                        }
                    }
                })
                .to_string();
                post_rpc(&url, &body, Some(&session)).0
            };
            let changed = press("Down");
            assert!(changed.contains("MENU-2"), "wait for change: {changed}");
            let still = press("Up");
            assert!(still.contains("did not change"), "unchanged screen: {still}");

            drop(server);
            let _ = responder.join();
        }

        #[test]
        fn wants_ansi_matches_loosely() {
            assert!(wants_ansi(Some("ansi")));
            assert!(wants_ansi(Some("ANSI")));
            assert!(wants_ansi(Some("  ansi  ")));
            assert!(!wants_ansi(None));
            assert!(!wants_ansi(Some("text")));
            assert!(!wants_ansi(Some("")));
        }

        /// `format: "ansi"` routes to `ScreenAnsi`; default stays plain.
        #[test]
        fn get_screen_format_selects_query() {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            let (tx, rx) = crossbeam_channel::unbounded();
            let server = start_pane_mcp(rt.handle(), tx, 7, 0).expect("server starts");
            let url = format!("http://127.0.0.1:{}/mcp", server.port);

            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let responder = spawn_responder(rx, stop.clone());

            let init = serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": { "name": "termrs-test", "version": "0.0" }
                }
            })
            .to_string();
            let (_, session) = post_rpc(&url, &init, None);
            let session = session.expect("initialize returned a session id");
            let ready = serde_json::json!({
                "jsonrpc": "2.0", "method": "notifications/initialized"
            })
            .to_string();
            let _ = post_rpc(&url, &ready, Some(&session));

            let call = |id: i64, args: serde_json::Value| -> String {
                let body = serde_json::json!({
                    "jsonrpc": "2.0", "id": id, "method": "tools/call",
                    "params": { "name": "termrs_get_screen", "arguments": args }
                })
                .to_string();
                post_rpc(&url, &body, Some(&session)).0
            };

            let plain = call(3, serde_json::json!({}));
            assert!(plain.contains("SCREEN-CONTENT"), "plain default: {plain}");
            assert!(!plain.contains("u001b["), "plain has no SGR: {plain}");

            let ansi = call(4, serde_json::json!({ "format": "ansi" }));
            // JSON-RPC bodies escape ESC as \u001b, so match the escaped form.
            assert!(ansi.contains("u001b[31mRED"), "ansi SGR: {ansi}");

            stop.store(true, Ordering::Relaxed);
            let _ = responder.join();
            drop(server);
        }
}

mod server_tests {

    #![allow(unused_imports)]
    use crate::server::*;
    use std::io::Read;
    use std::net::IpAddr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use crossbeam_channel::{Receiver, Sender};
    use serde::Deserialize;
    use tiny_http::{Header, Method, Request, Response, Server};

        #[test]
        fn format_ansi_is_detected_case_insensitively() {
            assert!(query_has_ansi("format=ansi"));
            assert!(query_has_ansi("foo=1&format=ANSI"));
            assert!(query_has_ansi("format= ansi "));
            assert!(!query_has_ansi(""));
            assert!(!query_has_ansi("format=plain"));
            assert!(!query_has_ansi("noformat=ansi"));
        }

        #[test]
        fn browser_and_rebinding_requests_are_refused() {
            // Local tools (curl, scripts) send no Origin and an IP/localhost Host.
            assert!(check_origin(None, Some("127.0.0.1:12345")).is_ok());
            assert!(check_origin(None, Some("localhost:80")).is_ok());
            assert!(check_origin(None, Some("[::1]:80")).is_ok());
            assert!(check_origin(None, Some("192.168.1.5:80")).is_ok());
            assert!(check_origin(None, None).is_ok(), "HTTP/1.0 has no Host");
            // Any Origin means a web page is driving the request (CSRF).
            assert!(check_origin(Some("https://evil.example"), Some("127.0.0.1:1")).is_err());
            assert!(check_origin(Some("null"), None).is_err());
            // A hostname that merely resolves to loopback is DNS rebinding.
            assert!(check_origin(None, Some("evil.example:80")).is_err());
            assert!(check_origin(None, Some("127.0.0.1.evil.example")).is_err());
        }

        #[test]
        fn host_splitting_handles_ports_and_ipv6() {
            assert_eq!(split_host("example.com:80"), "example.com");
            assert_eq!(split_host("example.com"), "example.com");
            assert_eq!(split_host("[::1]:80"), "::1");
            assert_eq!(split_host("::1"), "::1");
            assert!(binds_loopback_only("127.0.0.1:9000"));
            assert!(binds_loopback_only("localhost:9000"));
            assert!(binds_loopback_only("[::1]:9000"));
            assert!(!binds_loopback_only("0.0.0.0:9000"));
            assert!(!binds_loopback_only("192.168.1.2:9000"));
        }

        /// End to end over a real socket: guards hold and replies are matched to
        /// the request that asked, even with several in flight.
        #[test]
        fn serves_requests_and_blocks_browser_origins() {
            use std::io::{Read as _, Write as _};
            use std::net::TcpStream;

            // Pick a free port, then let the server bind it.
            let port = std::net::TcpListener::bind("127.0.0.1:0")
                .and_then(|l| l.local_addr())
                .map(|a| a.port())
                .expect("free port");
            let handle = start_server(&format!("127.0.0.1:{port}")).expect("bind");

            // Answer queries on a fake UI thread.
            let rx = handle.cmd_rx.clone();
            std::thread::spawn(move || {
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        ServerCommand::GetStatus { ansi, reply } => {
                            let _ = reply.send(format!("status ansi={ansi}"));
                        }
                        ServerCommand::GetPanes { reply } => {
                            let _ = reply.send("[]".to_string());
                        }
                        _ => {}
                    }
                }
            });

            let send = |raw: String| -> String {
                let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
                s.set_read_timeout(Some(Duration::from_secs(10))).expect("timeout");
                s.write_all(raw.as_bytes()).expect("write");
                let mut out = String::new();
                let _ = s.read_to_string(&mut out);
                out
            };
            let get = |path: &str, extra: &str| {
                send(format!(
                    "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{extra}Connection: close\r\n\r\n"
                ))
            };

            let ok = get("/status?format=ansi", "");
            assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
            assert!(ok.ends_with("status ansi=true"), "{ok}");
            let panes = get("/panes", "");
            assert!(panes.contains("application/json") && panes.ends_with("[]"), "{panes}");

            // CSRF: a cross-origin POST (text/plain skips preflight) must not run.
            let body = r#"{"command":"calc"}"#;
            let csrf = send(format!(
                "POST /command HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://evil.example\r\n\
                 Content-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ));
            assert!(csrf.starts_with("HTTP/1.1 403"), "{csrf}");
            // DNS rebinding: attacker hostname in Host.
            let rebound = send(format!(
                "GET /status HTTP/1.1\r\nHost: evil.example:{port}\r\nConnection: close\r\n\r\n"
            ));
            assert!(rebound.starts_with("HTTP/1.1 403"), "{rebound}");
            // Oversized bodies are cut off instead of buffered.
            let big = "x".repeat(70 * 1024);
            let huge = send(format!(
                "POST /command HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{big}",
                big.len()
            ));
            assert!(huge.starts_with("HTTP/1.1 413"), "{huge}");
            assert_eq!(get("/nope", "").lines().next(), Some("HTTP/1.1 404 Not Found"));
        }
}

mod share_tests {
    #![allow(unused_imports)]
    use crate::share::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use iroh::endpoint::{Connection, presets};
    use iroh::protocol::{AcceptError, ProtocolHandler, Router};
    use iroh::{Endpoint, EndpointId};
    use iroh_tickets::endpoint::EndpointTicket;
    use termrs_share_proto::{ALPN, Frame, LEN_PREFIX, MAX_BODY, Mode, body_len};

        #[test]
        fn codes_are_random_and_unambiguous() {
            let a = generate_code(6);
            let b = generate_code(6);
            assert_eq!(a.len(), 6);
            assert!(a.chars().all(|c| c.is_ascii_alphanumeric()));
            assert!(!a.contains(['0', 'O', '1', 'I']), "code: {a}");
            // Astronomically unlikely to collide; guards a broken generator.
            assert_ne!(a, b);
            assert_eq!(generate_code(1).len(), 4, "clamped to minimum 4");
        }

        fn shared_with(allow_control: bool) -> ShareShared {
            let (query_tx, _rx) = crossbeam_channel::unbounded();
            let (out_tx, _keep) = tokio::sync::broadcast::channel(4);
            ShareShared {
                pane_id: 1,
                code: "CODE".into(),
                allow_control,
                out_tx,
                query_tx,
                controller: Mutex::new(None),
                bad_codes: AtomicUsize::new(0),
            }
        }

        #[test]
        fn controller_is_exclusive_and_releasable() {
            let shared = shared_with(true);
            let a = iroh::SecretKey::generate().public();
            let b = iroh::SecretKey::generate().public();
            assert!(shared.claim_controller(&a), "first viewer controls");
            assert!(shared.claim_controller(&a), "same viewer keeps control");
            assert!(!shared.claim_controller(&b), "second viewer is read-only");
            shared.release_controller(&b);
            assert!(shared.claim_controller(&a), "wrong release is ignored");
            shared.release_controller(&a);
            assert!(shared.claim_controller(&b), "control transfers after release");
        }

        #[test]
        fn control_can_be_disabled() {
            let shared = shared_with(false);
            let a = iroh::SecretKey::generate().public();
            assert!(!shared.claim_controller(&a), "control disabled for everyone");
        }

        #[test]
        fn links_carry_ticket_and_code() {
            assert_eq!(
                build_link("https://x/#", "TICKET", "AB12"),
                "https://x/##ticket=TICKET&code=AB12"
            );
            assert_eq!(build_link("", "TICKET", "AB12"), "TICKET");
        }

        #[test]
        fn qr_matrix_has_quiet_zone_and_finder_pattern() {
            let qr = ShareQr::new(7, "AB12", "https://example.test/#ticket=t&code=AB12")
                .expect("link encodes");
            assert_eq!(qr.pane_id, 7);
            assert_eq!(qr.code, "AB12");
            assert_eq!(qr.side() % 2, 1, "QR symbols have odd width");
            assert_eq!(qr.rows(), qr.side().div_ceil(2));
            // Four-module quiet zone on every side.
            for i in 0..qr.side() {
                assert!(!qr.is_dark(i, 0));
                assert!(!qr.is_dark(i, 3));
                assert!(!qr.is_dark(0, i));
                assert!(!qr.is_dark(3, i));
                assert!(!qr.is_dark(i, qr.side() - 1));
                assert!(!qr.is_dark(qr.side() - 1, i));
            }
            // Top-left finder pattern starts right after the quiet zone:
            // dark corner, light inner ring, dark centre.
            assert!(qr.is_dark(4, 4));
            assert!(!qr.is_dark(5, 5));
            assert!(qr.is_dark(7, 7));
            // Out-of-bounds reads are light (odd-width final half-row padding).
            assert!(!qr.is_dark(qr.side(), 0));
            assert!(!qr.is_dark(0, qr.side()));
        }

        #[test]
        fn qr_rejects_oversized_link() {
            let long = "x".repeat(5000);
            assert!(ShareQr::new(1, "C", &long).is_err());
        }

        /// The session code is compared exactly (not by prefix) and without an
        /// early exit on the first differing byte.
        #[test]
        fn session_code_must_match_exactly() {
            assert!(code_matches("AB12", "AB12"));
            assert!(!code_matches("AB12", "AB13"));
            assert!(!code_matches("AB12", "AB1"));
            assert!(!code_matches("AB12", "AB123"));
            assert!(!code_matches("AB12", ""));
            assert!(!code_matches("", "AB12"));
        }

        /// A peer claiming a huge body is refused before the buffer is allocated,
        /// and a zero-length frame is an error rather than an index panic.
        #[test]
        fn oversized_and_empty_frames_are_refused() {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let mut huge: &[u8] = &[0, 0, 1, 0]; // body_len = 256
            let err = rt
                .block_on(read_frame_capped(&mut huge, 10))
                .expect_err("body over the cap");
            assert!(err.contains("exceeds limit"), "err: {err}");
            let mut empty: &[u8] = &[0, 0, 0, 0];
            assert!(rt.block_on(read_frame_capped(&mut empty, 10)).is_err());
        }

        /// Real iroh round-trip: a client dials the ticket, gets the snapshot and
        /// its input reaches the host. Needs network (n0 relays); run with
        /// `cargo test -p termrs-term end_to_end_share -- --ignored --nocapture`.
        #[test]
        #[ignore = "requires network (n0 relays)"]
        fn end_to_end_share() {
            use std::str::FromStr;
            use std::sync::atomic::{AtomicBool, Ordering};
            use std::sync::Arc;
            use termrs_share_proto::Hello;

            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();

            // Stand-in UI thread: answers snapshot/input queries.
            let (query_tx, query_rx) = crossbeam_channel::unbounded::<ShareQuery>();
            let got_input = Arc::new(AtomicBool::new(false));
            let got_input2 = got_input.clone();
            let responder = std::thread::spawn(move || {
                while let Ok(q) = query_rx.recv() {
                    let reply = match q.kind {
                        ShareQueryKind::Snapshot { .. } => ShareReply::Bytes(b"SNAP".to_vec()),
                        ShareQueryKind::Input(b) => {
                            if b == b"typing" {
                                got_input2.store(true, Ordering::SeqCst);
                            }
                            ShareReply::Ok
                        }
                    };
                    let _ = q.reply.send(reply);
                }
            });

            let session = rt.block_on(async {
                let session = start(rt.handle(), query_tx, 1, "CODE".into(), "https://page/", true)
                    .expect("share starts");

                // The ticket must carry a relay address, or browsers (which are
                // relay-only) cannot dial the endpoint.
                let ticket = EndpointTicket::from_str(&session.ticket).expect("ticket parses");
                assert!(
                    ticket.endpoint_addr().addrs.iter().any(|a| a.is_relay()),
                    "ticket has no relay address: {ticket:?}"
                );

                // Dial as a viewer.
                let client = Endpoint::builder(presets::N0)
                    .bind()
                    .await
                    .expect("client binds");
                client.online().await;
                let conn = client
                    .connect(ticket.endpoint_addr().clone(), ALPN)
                    .await
                    .expect("connects to host");
                let (mut send, mut recv) = conn.open_bi().await.expect("opens bi stream");
                write_frame(
                    &mut send,
                    &Frame::Hello(Hello {
                        mode: Mode::Control,
                        cols: 80,
                        rows: 24,
                        code: "CODE".into(),
                    }),
                )
                .await
                .expect("sends hello");

                match read_frame(&mut recv).await.expect("reads frame") {
                    Frame::Snapshot(b) => assert_eq!(b, b"SNAP"),
                    other => panic!("expected snapshot, got {other:?}"),
                }

                write_frame(&mut send, &Frame::Input(b"typing".to_vec()))
                    .await
                    .expect("sends input");
                tokio::time::sleep(Duration::from_millis(500)).await;
                assert!(
                    got_input.load(Ordering::SeqCst),
                    "host did not receive the viewer's input"
                );

                conn.close(0u8.into(), b"done");
                session
            });

            drop(session);
            drop(responder);
            rt.shutdown_background();
        }

        /// Diagnostic: dial a live share ticket and report what the host sends.
        /// Run with:
        /// `TERMRS_TICKET=<ticket> TERMRS_CODE=<code> cargo test -p termrs-term dial_shared_ticket -- --ignored --nocapture`
        #[test]
        #[ignore = "diagnostic; needs a live host and its ticket"]
        fn dial_shared_ticket() {
            use std::str::FromStr;
            use termrs_share_proto::Hello;

            let ticket_str = std::env::var("TERMRS_TICKET").expect("set TERMRS_TICKET");
            let code = std::env::var("TERMRS_CODE").unwrap_or_default();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let ticket = match EndpointTicket::from_str(&ticket_str) {
                    Ok(t) => t,
                    Err(e) => {
                        eprintln!("TICKET PARSE FAILED: {e}");
                        return;
                    }
                };
                eprintln!("endpoint id: {}", ticket.endpoint_addr().id);
                for a in &ticket.endpoint_addr().addrs {
                    eprintln!("addr: {a:?}  relay={}", a.is_relay());
                }
                let client = match Endpoint::builder(presets::N0).bind().await {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("CLIENT BIND FAILED: {e}");
                        return;
                    }
                };
                client.online().await;
                eprintln!("client online; dialing host…");
                let conn = match client
                    .connect(ticket.endpoint_addr().clone(), ALPN)
                    .await
                {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("CONNECT FAILED: {e}");
                        return;
                    }
                };
                eprintln!("CONNECTED");
                let (mut send, mut recv) = conn.open_bi().await.expect("open_bi");
                write_frame(
                    &mut send,
                    &Frame::Hello(Hello {
                        mode: Mode::Control,
                        cols: 80,
                        rows: 24,
                        code,
                    }),
                )
                .await
                .expect("hello");
                for _ in 0..3 {
                    match read_frame(&mut recv).await {
                        Ok(Frame::Snapshot(b)) => {
                            eprintln!("SNAPSHOT {} bytes: {:?}", b.len(), &b[..b.len().min(80)]);
                        }
                        Ok(Frame::Output(b)) => eprintln!("OUTPUT {} bytes", b.len()),
                        Ok(Frame::Error(e)) => eprintln!("HOST ERROR: {e}"),
                        Ok(other) => eprintln!("FRAME: {other:?}"),
                        Err(e) => {
                            eprintln!("READ ENDED: {e}");
                            break;
                        }
                    }
                }
                conn.close(0u8.into(), b"done");
            });
            rt.shutdown_background();
        }
}

mod ansi_tests {
    #![allow(unused_imports)]
    use crate::ansi::*;

        fn strip_ansi(s: &str) -> String {
            strip_ansi_markers(s).0
        }

        #[test]
        fn strips_sgr_and_cursor_sequences() {
            let raw = "\x1b[1;32mhello\x1b[0m world\x1b[K\r\n\x1b[2Kprompt> ";
            assert_eq!(strip_ansi(raw), "hello world\nprompt> ");
        }

        #[test]
        fn strips_osc_hyperlinks_and_titles() {
            // OSC payloads (titles, hyperlinks) are dropped entirely.
            let raw = "\x1b]0;title\x07text\x1b]8;;http://x\x07link\x1b]8;;\x07";
            assert_eq!(strip_ansi(raw), "textlink");
        }

        #[test]
        fn lone_cr_becomes_newline() {
            assert_eq!(strip_ansi("a\rb"), "a\nb");
        }

        #[test]
        fn drops_other_controls_keeps_tabs() {
            assert_eq!(strip_ansi("a\x00b\tc\x07"), "ab\tc");
        }

        #[test]
        fn records_prompt_marker_offsets() {
            // ESC ] 133;A ST, then a prompt line.
            let raw = "out\x1b]133;A\x1b\\PS> ";
            let (text, marks) = strip_ansi_markers(raw);
            assert_eq!(text, "outPS> ");
            assert_eq!(marks, vec![3]);
        }

        #[test]
        fn osc7_bel_and_st_terminators() {
            let bel = "hi\x1b]7;file://host/C:/Users/me\x07there";
            let st = "hi\x1b]7;file:///home/user\x1b\\there";
            let got: Vec<String> = extract_osc7_dirs(bel)
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            assert_eq!(got, vec!["C:/Users/me"]);
            let got: Vec<String> = extract_osc7_dirs(st)
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            // Unix path keeps its leading slash.
            assert_eq!(got, vec!["/home/user"]);
        }

        #[test]
        fn osc7_percent_decoding_and_skips_junk() {
            let raw = "\x1b]7;file://h/C:/My%20Docs%2Fa\x07\x1b]0;title\x07\x1b]7;notauri\x07";
            let got: Vec<String> = extract_osc7_dirs(raw)
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            assert_eq!(got, vec!["C:/My Docs/a"]);
            // Unterminated tail yields nothing (caller retries with more bytes).
            assert!(extract_osc7_dirs("\x1b]7;file://h/C:/half").is_empty());
            // Bad `%` survives literally, empty path is dropped.
            assert_eq!(percent_decode("a%2Fb%zzc%"), "a/b%zzc%");
            assert!(osc7_uri_to_path("file://h").is_none());
        }
}

mod kitty_tests {
    #![allow(unused_imports)]
    use crate::kitty::*;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::sync::Arc;
    use base64::Engine as _;

        /// A 1x1 RGBA image `[1, 2, 3, 4]` in base64 (standard, padded).
        const PIXEL: &str = "AQIDBA==";

        fn transmit(id: u32, virtual_placement: bool, more: Option<u32>) -> Vec<u8> {
            let u = if virtual_placement { 1 } else { 0 };
            let m = match more {
                Some(m) => format!(",m={m}"),
                None => String::new(),
            };
            format!("\x1b_Gi={id},a=T,f=32,U={u},s=1,v=1{m};{PIXEL}\x1b\\").into_bytes()
        }

        fn transmit_rgba(id: u32, width: u32, height: u32) -> Vec<u8> {
            let raw = vec![0u8; width as usize * height as usize * 4];
            let data = base64::engine::general_purpose::STANDARD.encode(raw);
            format!("\x1b_Gi={id},a=T,f=32,U=1,s={width},v={height};{data}\x1b\\").into_bytes()
        }

        /// Feed bytes through a throwaway parser (most tests only care about the
        /// store's state).
        fn feed(store: &mut KittyStore, bytes: &[u8]) {
            let mut parser = vt100::Parser::new(4, 4, 0);
            store.feed(bytes, &mut parser);
        }

        #[test]
        fn parses_control_pairs() {
            let c = parse_control("a=T,f=32,s=20,v=10,i=42,U=1,m=1");
            assert_eq!(c.action, Some('T'));
            assert_eq!(c.format, Some(32));
            assert_eq!((c.width, c.height), (Some(20), Some(10)));
            assert_eq!(c.id, Some(42));
            assert!(c.virtual_placement && c.more);
        }

        #[test]
        fn capability_query_is_answered_ok() {
            let mut store = KittyStore::new();
            let mut parser = vt100::Parser::new(4, 4, 0);
            let reply = store.feed(
                b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\",
                &mut parser,
            );
            assert_eq!(reply, b"\x1b_Gi=31;OK\x1b\\");
        }

        #[test]
        fn compression_probe_is_refused() {
            let mut store = KittyStore::new();
            let mut parser = vt100::Parser::new(4, 4, 0);
            let reply = store.feed(
                b"\x1b_Gi=32,s=1,v=1,a=q,t=d,f=24,o=z;AAAA\x1b\\",
                &mut parser,
            );
            assert_eq!(reply, b"\x1b_Gi=32;EINVAL\x1b\\");
        }

        #[test]
        fn stores_a_transmitted_image_split_across_reads() {
            let mut store = KittyStore::new();
            // Split mid control string and mid payload across two feeds.
            let seq = transmit(7, true, None);
            let (a, b) = seq.split_at(seq.len() / 2);
            feed(&mut store, a);
            feed(&mut store, b);
            assert_eq!(store.len(), 1);
        }

        #[test]
        fn placeholder_cell_maps_to_image() {
            let mut store = KittyStore::new();
            feed(&mut store, &transmit(7, true, None));

            // Draw the placeholder with the image id (low 24 bits) as fg colour.
            let mut parser = vt100::Parser::new(4, 4, 0);
            let bytes = format!("\x1b[38;2;0;0;7m{PLACEHOLDER}");
            parser.process(bytes.as_bytes());

            let gs = store.graphics(parser.screen(), 3, (1, 1, 4, 4), (8, 16));
            assert_eq!(gs.len(), 1);
            let g = &gs[0];
            assert_eq!(g.cells, (1, 1, 1, 1));
            assert_eq!((g.width, g.height), (1, 1));
            assert_eq!(g.image.as_slice(), &[1, 2, 3, 4]);
        }

        #[test]
        fn placeholder_box_spans_all_cells() {
            let mut store = KittyStore::new();
            feed(&mut store, &transmit(9, true, None));
            // Two placeholder cells on one row, sharing the id colour.
            let mut parser = vt100::Parser::new(4, 4, 0);
            let bytes = format!("\x1b[38;2;0;0;9m{PLACEHOLDER}{PLACEHOLDER}");
            parser.process(bytes.as_bytes());
            let gs = store.graphics(parser.screen(), 0, (0, 0, 4, 4), (8, 16));
            assert_eq!(gs.len(), 1);
            assert_eq!(gs[0].cells, (0, 0, 2, 1));
        }

        /// Text drawn over part of the placeholder grid (e.g. a modal popup) must
        /// split the image into runs instead of one bounding box that covers it.
        #[test]
        fn placeholder_holes_split_into_runs() {
            let mut store = KittyStore::new();
            feed(&mut store, &transmit(9, true, None));
            let mut parser = vt100::Parser::new(4, 4, 0);
            let bytes = format!("\x1b[38;2;0;0;9m{PLACEHOLDER} {PLACEHOLDER}");
            parser.process(bytes.as_bytes());

            let gs = store.graphics(parser.screen(), 0, (0, 0, 4, 4), (8, 16));
            assert_eq!(gs.len(), 2, "hole should split the image into two runs");
            assert_eq!(gs[0].cells, (0, 0, 1, 1));
            assert_eq!(gs[1].cells, (2, 0, 1, 1));
            assert_eq!(gs[0].key, gs[1].key);
            assert_eq!((gs[0].placement, gs[1].placement), (0, 1));
            assert!(gs[0].uv[0].abs() < f32::EPSILON);
            assert!((gs[0].uv[2] - 1.0 / 3.0).abs() < 1e-6);
            assert!((gs[1].uv[0] - 2.0 / 3.0).abs() < 1e-6);
            assert!((gs[1].uv[2] - 1.0).abs() < f32::EPSILON);
        }

        /// Identical runs on consecutive rows collapse into one taller rectangle.
        #[test]
        fn placeholder_rows_merge_vertically() {
            let mut store = KittyStore::new();
            feed(&mut store, &transmit(9, true, None));
            let mut parser = vt100::Parser::new(4, 4, 0);
            let bytes = format!(
                "\x1b[38;2;0;0;9m{PLACEHOLDER}{PLACEHOLDER}\x1b[2;1H{PLACEHOLDER}{PLACEHOLDER}"
            );
            parser.process(bytes.as_bytes());

            let gs = store.graphics(parser.screen(), 0, (0, 0, 4, 4), (8, 16));
            assert_eq!(gs.len(), 1);
            assert_eq!(gs[0].cells, (0, 0, 2, 2));
            assert_eq!(gs[0].uv, [0.0, 0.0, 1.0, 1.0]);
        }

        /// A popup covering the bottom of the placeholder grid must not make the
        /// remaining row sample the whole image.
        #[test]
        fn placeholder_uv_uses_full_image_when_bottom_is_occluded() {
            let mut store = KittyStore::new();
            store.set_cell_px(8, 16);
            feed(&mut store, &transmit_rgba(9, 24, 32));
            let mut parser = vt100::Parser::new(4, 4, 0);
            // Let the store learn the full 3x2 grid first.
            let bytes = format!(
                "\x1b[38;2;0;0;9m{PLACEHOLDER}{PLACEHOLDER}{PLACEHOLDER}\x1b[2;1H{PLACEHOLDER}{PLACEHOLDER}{PLACEHOLDER}"
            );
            parser.process(bytes.as_bytes());
            let full = store.graphics(parser.screen(), 0, (0, 0, 4, 4), (8, 16));
            assert_eq!(full.len(), 1);
            assert_eq!(full[0].cells, (0, 0, 3, 2));
            assert_eq!(full[0].uv, [0.0, 0.0, 1.0, 1.0]);

            // A popup overwrites the bottom row.
            parser.process(b"\x1b[2;1H   ");
            let gs = store.graphics(parser.screen(), 0, (0, 0, 4, 4), (8, 16));
            assert_eq!(gs.len(), 1);
            assert_eq!(gs[0].cells, (0, 0, 3, 1));
            assert_eq!(gs[0].uv, [0.0, 0.0, 1.0, 0.5]);
        }

        /// A high-resolution image placed in a smaller cell grid must not be
        /// cropped by deriving the grid from its pixel dimensions.
        #[test]
        fn placeholder_uv_keeps_full_grid_for_high_res_image() {
            let mut store = KittyStore::new();
            store.set_cell_px(8, 16);
            feed(&mut store, &transmit_rgba(9, 80, 64));
            let mut parser = vt100::Parser::new(4, 4, 0);
            let bytes = format!(
                "\x1b[38;2;0;0;9m{PLACEHOLDER}{PLACEHOLDER}{PLACEHOLDER}\x1b[2;1H{PLACEHOLDER}{PLACEHOLDER}{PLACEHOLDER}"
            );
            parser.process(bytes.as_bytes());

            let gs = store.graphics(parser.screen(), 0, (0, 0, 4, 4), (8, 16));
            assert_eq!(gs.len(), 1);
            assert_eq!(gs[0].cells, (0, 0, 3, 2));
            assert_eq!(gs[0].uv, [0.0, 0.0, 1.0, 1.0]);
        }

        #[test]
        fn chunked_transmission_reassembles() {
            let mut store = KittyStore::new();
            feed(&mut store, b"\x1b_Gi=9,a=T,f=32,s=1,v=1,m=1;AQID\x1b\\");
            assert_eq!(store.len(), 0, "nothing stored until the last chunk");
            feed(&mut store, b"\x1b_Gm=0;BA==\x1b\\");
            assert_eq!(store.len(), 1);
        }

        #[test]
        fn deleting_all_drops_images() {
            let mut store = KittyStore::new();
            feed(&mut store, &transmit(7, true, None));
            assert_eq!(store.len(), 1);
            feed(&mut store, b"\x1b_Ga=d,d=a\x1b\\");
            assert_eq!(store.len(), 0);
        }

        #[test]
        fn retains_generation_across_retransmit() {
            let mut store = KittyStore::new();
            feed(&mut store, &transmit(7, true, None));
            let g1 = store.images.get(&7).map(|i| i.generation).unwrap();
            feed(&mut store, &transmit(7, true, None));
            let g2 = store.images.get(&7).map(|i| i.generation).unwrap();
            assert!(g2 > g1, "retransmit must bump the generation");
        }

        /// A 2x2 PNG in base64, for the iTerm2 sequence.
        fn tiny_png() -> Vec<u8> {
            let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([10, 20, 30, 255]));
            let mut buf = Vec::new();
            img.write_to(
                &mut std::io::Cursor::new(&mut buf),
                image::ImageFormat::Png,
            )
            .unwrap();
            buf
        }

        /// iTerm2 `ESC ] 1337 ; File=…` places the image at the cursor; the parser
        /// cursor is captured at the point the sequence is written.
        #[test]
        fn iterm2_inline_image_anchors_at_cursor() {
            let mut store = KittyStore::new();
            let mut parser = vt100::Parser::new(6, 20, 0);
            parser.process(b"\x1b[3;4H"); // cursor -> row 2, col 3 (0-based)

            let png = tiny_png();
            let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
            let seq = format!(
                "\x1b]1337;File=inline=1;size={};width=2px;height=2px;doNotMoveCursor=1:{b64}\x07",
                png.len()
            );
            let replies = store.feed(seq.as_bytes(), &mut parser);
            assert!(replies.is_empty());

            let gs = store.graphics(parser.screen(), 1, (0, 0, 20, 6), (8, 16));
            assert_eq!(gs.len(), 1, "iTerm2 image becomes one graphic");
            assert_eq!(gs[0].cells.0, 3, "placed at the captured cursor column");
            assert_eq!(gs[0].cells.1, 2, "placed at the captured cursor row");
            // 2px / 8px cell -> 1 cell; 2px / 16px cell -> 1 cell.
            assert_eq!((gs[0].cells.2, gs[0].cells.3), (1, 1));
            assert_eq!((gs[0].width, gs[0].height), (2, 2));
        }

        /// iTerm2 images are attached to their cells, like WezTerm: any later write
        /// or erase over those cells removes the image (yazi never sends a delete).
        #[test]
        fn iterm2_image_is_dropped_when_its_cells_are_overwritten() {
            let mut store = KittyStore::new();
            let mut parser = vt100::Parser::new(6, 20, 0);
            parser.process(b"\x1b[3;4H");

            let png = tiny_png();
            let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
            let seq = format!("\x1b]1337;File=inline=1;size={};width=2px;height=2px:{b64}\x07", png.len());
            store.feed(seq.as_bytes(), &mut parser);
            assert_eq!(
                store.graphics(parser.screen(), 0, (0, 0, 20, 6), (8, 16)).len(),
                1
            );

            // What yazi does when the next entry has a text preview.
            store.feed(b"\x1b[3;4Hhello", &mut parser);
            assert!(store
                .graphics(parser.screen(), 0, (0, 0, 20, 6), (8, 16))
                .is_empty());

            // And what it does for an empty preview: erase the cells.
            parser.process(b"\x1b[3;4H");
            store.feed(seq.as_bytes(), &mut parser);
            assert_eq!(
                store.graphics(parser.screen(), 0, (0, 0, 20, 6), (8, 16)).len(),
                1
            );
            store.feed(b"\x1b[3;4H\x1b[1X", &mut parser);
            assert!(store
                .graphics(parser.screen(), 0, (0, 0, 20, 6), (8, 16))
                .is_empty());
        }

        /// Leaving the alternate screen discards its placements: yazi exits without
        /// deleting its iTerm2 preview, so the image must not outlive it.
        #[test]
        fn leaving_alt_screen_drops_direct_placement() {
            let mut store = KittyStore::new();
            let mut parser = vt100::Parser::new(6, 20, 0);
            store.feed(b"\x1b[?1049h", &mut parser);
            let png = tiny_png();
            let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
            let seq = format!("\x1b]1337;File=inline=1:{b64}\x07");
            store.feed(seq.as_bytes(), &mut parser);
            assert_eq!(
                store.graphics(parser.screen(), 0, (0, 0, 20, 6), (8, 16)).len(),
                1
            );

            store.feed(b"\x1b[?1049l", &mut parser);
            assert!(store
                .graphics(parser.screen(), 0, (0, 0, 20, 6), (8, 16))
                .is_empty());
        }

        /// A direct placement is clipped to the pane grid so a large image cannot
        /// spill over a neighbouring pane.
        #[test]
        fn direct_placement_clipped_to_pane() {
            let mut store = KittyStore::new();
            let mut parser = vt100::Parser::new(6, 20, 0);
            parser.process(b"\x1b[2;16H"); // row 1, col 15 (0-based)
            let img = image::RgbaImage::from_pixel(100, 100, image::Rgba([10, 20, 30, 255]));
            let mut png = Vec::new();
            img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
                .unwrap();
            let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
            let seq = format!("\x1b]1337;File=inline=1;width=100px;height=100px:{b64}\x07");
            store.feed(seq.as_bytes(), &mut parser);

            let gs = store.graphics(parser.screen(), 0, (0, 0, 20, 6), (8, 16));
            assert_eq!(gs.len(), 1);
            assert_eq!(gs[0].cells, (15, 1, 5, 5));
        }

        /// A resize invalidates direct placements; the hosted program redraws the
        /// images it still wants, and stale art cannot linger over a new layout.
        #[test]
        fn resize_drops_direct_placements() {
            let mut store = KittyStore::new();
            let mut parser = vt100::Parser::new(6, 20, 0);
            let png = tiny_png();
            let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
            let seq = format!("\x1b]1337;File=inline=1:{b64}\x07");
            store.feed(seq.as_bytes(), &mut parser);
            assert_eq!(
                store.graphics(parser.screen(), 0, (0, 0, 20, 6), (8, 16)).len(),
                1
            );

            store.clear_placements();
            assert!(store
                .graphics(parser.screen(), 0, (0, 0, 20, 6), (8, 16))
                .is_empty());
        }

        /// A main-screen image is hidden (not dropped) while an app owns the
        /// alternate screen, and comes back when that app exits.
        #[test]
        fn main_screen_placement_hidden_during_alt_session() {
            let mut store = KittyStore::new();
            let mut parser = vt100::Parser::new(6, 20, 0);
            let png = tiny_png();
            let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
            let seq = format!("\x1b]1337;File=inline=1:{b64}\x07");
            store.feed(seq.as_bytes(), &mut parser);

            store.feed(b"\x1b[?1049h", &mut parser);
            assert!(store
                .graphics(parser.screen(), 0, (0, 0, 20, 6), (8, 16))
                .is_empty());

            store.feed(b"\x1b[?1049l", &mut parser);
            assert_eq!(
                store.graphics(parser.screen(), 0, (0, 0, 20, 6), (8, 16)).len(),
                1
            );
        }

        /// The sequence split across reads still completes and stores the image.
        #[test]
        fn iterm2_split_across_reads() {
            let mut store = KittyStore::new();
            let mut parser = vt100::Parser::new(6, 20, 0);
            let png = tiny_png();
            let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
            let seq = format!("\x1b]1337;File=inline=1;size={};width=auto:{b64}\x07", png.len());
            let (a, b) = seq.as_bytes().split_at(seq.len() / 2);
            store.feed(a, &mut parser);
            store.feed(b, &mut parser);
            assert_eq!(store.len(), 1);
        }

        /// A large image arriving in many small reads is scanned once, not once
        /// per read, and an ST split between two reads still terminates it.
        #[test]
        fn large_split_sequence_is_scanned_once() {
            let mut store = KittyStore::new();
            let mut parser = vt100::Parser::new(6, 20, 0);
            let b64 = base64::engine::general_purpose::STANDARD.encode(tiny_png());
            // Trailing bytes after IEND are ignored by the decoder but still
            // have to travel through `feed`.
            let mut png = tiny_png();
            png.resize(3 * 1024 * 1024, 0);
            let big = base64::engine::general_purpose::STANDARD.encode(&png);
            for payload in [b64, big] {
                let seq = format!("\x1b]1337;File=inline=1:{payload}\x1b\\").into_bytes();
                let (body, last) = seq.split_at(seq.len() - 1);
                let started = std::time::Instant::now();
                for chunk in body.chunks(1024) {
                    store.feed(chunk, &mut parser);
                }
                store.feed(last, &mut parser);
                eprintln!("fed {} bytes in {:?}", seq.len(), started.elapsed());
            }
            assert_eq!(store.len(), 2);
        }

        /// With a waker, pixels are decoded off-thread: the image is placed at
        /// once, drawn when they arrive, and dropped if they turn out corrupt.
        #[test]
        fn encoded_images_decode_in_the_background() {
            let (wake, woken) = crossbeam_channel::unbounded();
            let mut store = KittyStore::new();
            store.set_waker(wake);
            let mut parser = vt100::Parser::new(6, 20, 0);
            let wait = || woken.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            let draw = |store: &KittyStore, parser: &vt100::Parser| {
                store.graphics(parser.screen(), 1, (0, 0, 20, 6), (10, 20)).len()
            };

            store.feed(&iterm2_seq("width=2;height=1", &tiny_png()), &mut parser);
            assert_eq!(draw(&store, &parser), 0, "not drawn before collection");
            wait();
            assert_eq!(store.collect_decoded(), 1);
            assert_eq!(draw(&store, &parser), 1);

            // Valid header, truncated pixel data.
            let png = png_sized(64, 64);
            store.feed(&iterm2_seq("width=2", &png[..45]), &mut parser);
            wait();
            store.collect_decoded();
            assert_eq!(store.len(), 1, "corrupt image is removed");
        }

        /// The size-only sixel scan agrees with the full decoder.
        #[test]
        fn sixel_dimensions_match_decode() {
            for body in ["q#0;2;0;0;0~~-!5~$??", "q\"1;1;7;9~", "0;1q#1!3@-@"] {
                let img = crate::sixel::decode(body.as_bytes()).unwrap();
                assert_eq!(
                    crate::sixel::dimensions(body.as_bytes()),
                    Some((img.width, img.height)),
                    "{body}"
                );
            }
        }

        /// A non-image OSC (e.g. a window title) is left for the parser and stored
        /// as nothing.
        #[test]
        fn non_image_osc_is_ignored() {
            let mut store = KittyStore::new();
            let mut parser = vt100::Parser::new(4, 40, 0);
            store.feed(b"\x1b]0;title\x07", &mut parser);
            assert_eq!(store.len(), 0);
            assert_eq!(parser.screen().size(), (4, 40));
        }

        /// Hostile dimensions must be refused, not multiplied: `u32::MAX` squared
        /// overflows `usize` and used to abort the whole process.
        #[test]
        fn oversized_dimensions_are_rejected_without_overflow() {
            for fmt in [24, 32] {
                let control = parse_control(&format!("a=t,f={fmt},i=1,s=4294967295,v=4294967295"));
                assert!(decode(&[0; 16], &control).is_none());
            }
            let control = parse_control("a=t,f=32,i=1,s=8193,v=1");
            assert!(decode(&[0; 16], &control).is_none(), "side above MAX_DIM");
            let control = parse_control("a=t,f=32,i=1,s=8192,v=8192");
            assert!(decode(&[0; 16], &control).is_none(), "area above MAX_PIXELS");
            assert_eq!(pixel_count(8192, 2048), Some(16 * 1024 * 1024));
            assert_eq!(pixel_count(0, 5), None);
        }

        /// A valid PNG wider than the GPU-safe limit is refused (it would fail
        /// texture validation and abort the process), while a normal one decodes.
        #[test]
        fn png_wider_than_max_dim_is_refused() {
            let wide = image::RgbaImage::from_pixel(MAX_DIM + 8, 1, image::Rgba([1, 2, 3, 255]));
            let mut buf = Vec::new();
            wide.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
                .unwrap();
            assert!(decode_bounded(&buf).is_none());
            assert!(decode_bounded(&tiny_png()).is_some());
        }

        /// Endless `m=1` chunks cannot grow the reassembly buffer without bound.
        #[test]
        fn chunked_transmission_is_capped() {
            let mut store = KittyStore::new();
            let mut parser = vt100::Parser::new(4, 4, 0);
            let chunk = "A".repeat(4 * 1024 * 1024);
            let seq = format!("\x1b_Gi=1,a=t,f=32,s=1,v=1,m=1;{chunk}\x1b\\").into_bytes();
            for _ in 0..24 {
                store.feed(&seq, &mut parser);
            }
            let held = store.pending.as_ref().map_or(0, |p| p.data.len());
            assert!(held <= MAX_PENDING, "pending grew to {held} bytes");
        }

        /// The store evicts oldest-first once decoded bytes exceed the budget.
        #[test]
        fn store_is_bounded_by_bytes() {
            let mut store = KittyStore::new();
            let mut parser = vt100::Parser::new(4, 4, 0);
            // 2048x2048 RGBA = 16 MiB each; 20 of them is 320 MiB > the budget.
            for id in 1..=20 {
                store.feed(&transmit_rgba(id, 2048, 2048), &mut parser);
            }
            let bytes: usize = store.images.values().map(|i| i.rgba.len()).sum();
            assert!(bytes <= MAX_STORE_BYTES, "retained {bytes} bytes");
            assert!(store.images.contains_key(&20), "newest image must survive");
        }

        fn png_sized(width: u32, height: u32) -> Vec<u8> {
            let img =
                image::RgbaImage::from_pixel(width, height, image::Rgba([10, 20, 30, 255]));
            let mut buf = Vec::new();
            img.write_to(
                &mut std::io::Cursor::new(&mut buf),
                image::ImageFormat::Png,
            )
            .unwrap();
            buf
        }

        fn iterm2_seq(args: &str, png: &[u8]) -> Vec<u8> {
            let b64 = base64::engine::general_purpose::STANDARD.encode(png);
            format!(
                "\x1b]1337;File=inline=1;size={};{args}:{b64}\x07",
                png.len()
            )
            .into_bytes()
        }

        /// iTerm2 width/height accept bare cells, pixels and percent of the
        /// screen dimensions.
        #[test]
        fn iterm2_dimension_units_resolve_to_cells() {
            let png = png_sized(4, 2);
            for (args, want) in [
                ("width=3;height=2;doNotMoveCursor=1", (3, 2)),
                ("width=16px;height=32px;doNotMoveCursor=1", (2, 2)),
                ("width=50%;height=50%;doNotMoveCursor=1", (10, 3)),
            ] {
                let mut store = KittyStore::new();
                store.set_cell_px(8, 16);
                let mut parser = vt100::Parser::new(6, 20, 0);
                store.feed(&iterm2_seq(args, &png), &mut parser);
                let gs = store.graphics(parser.screen(), 0, (0, 0, 20, 6), (8, 16));
                assert_eq!(gs.len(), 1, "{args}");
                assert_eq!(
                    (gs[0].cells.2, gs[0].cells.3),
                    want,
                    "cell span for {args}"
                );
            }
        }

        /// A single explicit iTerm2 dimension keeps the image's aspect ratio.
        #[test]
        fn iterm2_single_dimension_preserves_aspect() {
            let png = png_sized(4, 2); // 2:1 image on square cells.
            for (args, want) in [
                ("width=4;doNotMoveCursor=1", (4, 2)),
                ("height=2;doNotMoveCursor=1", (4, 2)),
            ] {
                let mut store = KittyStore::new();
                store.set_cell_px(8, 8);
                let mut parser = vt100::Parser::new(6, 20, 0);
                parser.process(b"\x1b[2;2H");
                store.feed(&iterm2_seq(args, &png), &mut parser);
                let gs = store.graphics(parser.screen(), 0, (0, 0, 20, 6), (8, 8));
                assert_eq!(gs.len(), 1, "{args}");
                assert_eq!(gs[0].cells, (1, 1, want.0, want.1), "{args}");
            }
        }

        /// `doNotMoveCursor=1` leaves the cursor on the first image cell.
        #[test]
        fn iterm2_do_not_move_cursor_keeps_cursor_anchored() {
            let png = png_sized(2, 2);
            let mut store = KittyStore::new();
            store.set_cell_px(8, 16);
            let mut parser = vt100::Parser::new(6, 20, 0);
            parser.process(b"\x1b[3;4H");
            assert_eq!(parser.screen().cursor_position(), (2, 3));
            store.feed(
                &iterm2_seq("width=2;height=2;doNotMoveCursor=1", &png),
                &mut parser,
            );
            assert_eq!(parser.screen().cursor_position(), (2, 3));
            let gs = store.graphics(parser.screen(), 0, (0, 0, 20, 6), (8, 16));
            assert_eq!(gs.len(), 1);
            assert_eq!(gs[0].cells, (3, 2, 2, 2));

            store.feed(b"X", &mut parser);
            assert_eq!(parser.screen().cell(2, 3).unwrap().contents(), "X");
            assert_eq!(parser.screen().cursor_position(), (2, 4));
        }

        /// By default the iTerm2 cursor moves to column 0 of the line below the
        /// image; subsequent output lands there while the image stays put.
        #[test]
        fn iterm2_default_cursor_policy_advances_below_image() {
            let png = png_sized(2, 2);
            let mut store = KittyStore::new();
            store.set_cell_px(8, 16);
            let mut parser = vt100::Parser::new(6, 20, 0);
            parser.process(b"\x1b[3;4H");
            store.feed(&iterm2_seq("width=2;height=2", &png), &mut parser);
            assert_eq!(parser.screen().cursor_position(), (4, 0));
            let gs = store.graphics(parser.screen(), 0, (0, 0, 20, 6), (8, 16));
            assert_eq!(gs.len(), 1);
            assert_eq!(gs[0].cells, (3, 2, 2, 2));

            store.feed(b"Z", &mut parser);
            assert_eq!(parser.screen().cell(4, 0).unwrap().contents(), "Z");
            assert_eq!(
                store
                    .graphics(parser.screen(), 0, (0, 0, 20, 6), (8, 16))
                    .len(),
                1,
                "writing below the image does not overwrite its cells"
            );
        }

        /// Stamping an image at the bottom-right corner clips to the screen and
        /// must not scroll or panic.
        #[test]
        fn iterm2_stamping_at_bottom_right_does_not_scroll() {
            let png = png_sized(4, 4);
            let mut store = KittyStore::new();
            store.set_cell_px(8, 16);
            let mut parser = vt100::Parser::new(4, 4, 0);
            parser.process(b"AAAA\r\nBBBB\r\nCCCC\r\nDDDD");
            parser.process(b"\x1b[4;4H");
            store.feed(&iterm2_seq("width=4;height=4", &png), &mut parser);

            let gs = store.graphics(parser.screen(), 0, (0, 0, 4, 4), (8, 16));
            assert_eq!(gs.len(), 1);
            assert_eq!(gs[0].cells, (3, 3, 1, 1));
            assert_eq!(parser.screen().size(), (4, 4));
            assert_eq!(parser.screen().cursor_position(), (3, 0));
            assert_eq!(parser.screen().cell(0, 0).unwrap().contents(), "A");
            assert_eq!(parser.screen().cell(1, 0).unwrap().contents(), "B");
            assert_eq!(parser.screen().cell(2, 0).unwrap().contents(), "C");
            assert_eq!(parser.screen().cell(3, 0).unwrap().contents(), "D");
        }

        /// Continuation chunks may repeat the image id without repeating the
        /// action/format/dimensions; the first chunk's control fields survive
        /// and the final chunk completes the payload and placement.
        #[test]
        fn kitty_continuation_chunk_merges_control_and_stores_image() {
            let mut store = KittyStore::new();
            store.set_cell_px(8, 16);
            let mut parser = vt100::Parser::new(4, 4, 0);
            store.feed(
                b"\x1b_Gi=9,a=T,f=32,s=1,v=1,c=2,r=1,x=0,y=0,w=1,h=1,m=1;AQ\x1b\\",
                &mut parser,
            );
            assert_eq!(store.len(), 0);
            store.feed(b"\x1b_Gi=9,m=1;ID\x1b\\", &mut parser);
            assert_eq!(store.len(), 0);
            store.feed(b"\x1b_Gi=9,m=0;BA==\x1b\\", &mut parser);
            assert_eq!(store.len(), 1);

            let gs = store.graphics(parser.screen(), 0, (0, 0, 4, 4), (8, 16));
            assert_eq!(gs.len(), 1, "a=T from the first chunk still places");
            assert_eq!(gs[0].image.as_slice(), &[1, 2, 3, 4]);
            assert_eq!((gs[0].width, gs[0].height), (1, 1));
            assert_eq!(
                (gs[0].cells.2, gs[0].cells.3),
                (2, 1),
                "first chunk's c/r retained across continuation chunks"
            );
        }

        /// A direct placement's source crop is reflected in its UV rectangle.
        #[test]
        fn kitty_direct_placement_crop_maps_to_uv() {
            let mut store = KittyStore::new();
            store.set_cell_px(8, 16);
            let mut parser = vt100::Parser::new(4, 4, 0);
            let raw = vec![0u8; 4 * 4 * 4];
            let data = base64::engine::general_purpose::STANDARD.encode(raw);
            let seq = format!(
                "\x1b_Gi=7,a=T,f=32,U=0,s=4,v=4,c=2,r=2,x=1,y=1,w=2,h=2;{data}\x1b\\"
            );
            store.feed(seq.as_bytes(), &mut parser);

            let gs = store.graphics(parser.screen(), 0, (0, 0, 4, 4), (8, 16));
            assert_eq!(gs.len(), 1);
            assert_eq!(gs[0].cells, (0, 0, 2, 2));
            let want = [0.25f32, 0.25, 0.75, 0.75];
            for (got, want) in gs[0].uv.iter().zip(want) {
                assert!((got - want).abs() < 1e-6, "uv {:?} != {want:?}", gs[0].uv);
            }
        }

        /// With only `c=3`, rows follow the image aspect: a 64x32 image at
        /// 8x16 cells spans 3 cells wide (24 px) => 12 px tall => 1 row.
        #[test]
        fn kitty_partial_column_count_derives_rows_from_aspect() {
            let mut store = KittyStore::new();
            store.set_cell_px(8, 16);
            let mut parser = vt100::Parser::new(4, 4, 0);
            let raw = vec![0u8; 64 * 32 * 4];
            let data = base64::engine::general_purpose::STANDARD.encode(raw);
            let seq = format!("\x1b_Gi=7,a=T,f=32,U=0,s=64,v=32,c=3;{data}\x1b\\");
            store.feed(seq.as_bytes(), &mut parser);

            let gs = store.graphics(parser.screen(), 0, (0, 0, 4, 4), (8, 16));
            assert_eq!(gs.len(), 1);
            assert_eq!(gs[0].cells, (0, 0, 3, 1));
        }

        /// Kitty cursor policy: `C=1` keeps the cursor; `C=0` or absent moves it
        /// below the placement.
        #[test]
        fn kitty_cursor_policy_keeps_or_advances_cursor() {
            let mut store = KittyStore::new();
            store.set_cell_px(8, 16);
            let mut parser = vt100::Parser::new(6, 20, 0);
            let raw = vec![0u8; 8 * 16 * 4];
            let data = base64::engine::general_purpose::STANDARD.encode(raw);
            let place = |store: &mut KittyStore, parser: &mut vt100::Parser, policy: &str| {
                let seq = format!(
                    "\x1b_Gi=10,a=T,f=32,U=0,s=8,v=16,c=1,r=1{policy};{data}\x1b\\"
                );
                store.feed(seq.as_bytes(), parser);
            };

            parser.process(b"\x1b[2;3H");
            place(&mut store, &mut parser, ",C=1");
            assert_eq!(parser.screen().cursor_position(), (1, 2));
            let gs = store.graphics(parser.screen(), 0, (0, 0, 20, 6), (8, 16));
            assert_eq!(gs.len(), 1);
            assert_eq!(gs[0].cells, (2, 1, 1, 1));

            parser.process(b"\x1b[2;3H");
            place(&mut store, &mut parser, "");
            assert_eq!(parser.screen().cursor_position(), (2, 2));

            parser.process(b"\x1b[2;3H");
            place(&mut store, &mut parser, ",C=0");
            assert_eq!(parser.screen().cursor_position(), (2, 2));
        }

        /// Delete by placement id (`d=p`) and by cursor cell (`d=c`).
        #[test]
        fn kitty_delete_by_placement_id_and_cursor_cell() {
            let mut store = KittyStore::new();
            store.set_cell_px(8, 16);
            let mut parser = vt100::Parser::new(4, 4, 0);
            feed(&mut store, &transmit_rgba(7, 8, 16));
            store.feed(
                b"\x1b[1;1H\x1b_Gi=7,a=p,p=5,c=1,r=1,C=1\x1b\\",
                &mut parser,
            );
            store.feed(
                b"\x1b[2;2H\x1b_Gi=7,a=p,p=6,c=1,r=1,C=1\x1b\\",
                &mut parser,
            );
            let gs = store.graphics(parser.screen(), 0, (0, 0, 4, 4), (8, 16));
            assert_eq!(gs.len(), 2);
            assert!(gs.iter().any(|g| g.placement == 5));
            assert!(gs.iter().any(|g| g.placement == 6));

            store.feed(b"\x1b_Ga=d,d=p,p=5\x1b\\", &mut parser);
            let gs = store.graphics(parser.screen(), 0, (0, 0, 4, 4), (8, 16));
            assert_eq!(gs.len(), 1);
            assert_eq!(gs[0].placement, 6);

            // Cursor on the remaining placement's cell; d=c removes it.
            store.feed(b"\x1b[2;2H\x1b_Ga=d,d=c\x1b\\", &mut parser);
            assert!(store
                .graphics(parser.screen(), 0, (0, 0, 4, 4), (8, 16))
                .is_empty());
        }

        /// Graphics are returned sorted by z-index ascending (higher paints on top).
        #[test]
        fn kitty_graphics_sorted_by_z_index_ascending() {
            let mut store = KittyStore::new();
            store.set_cell_px(8, 16);
            let mut parser = vt100::Parser::new(6, 10, 0);
            feed(&mut store, &transmit_rgba(1, 8, 16));
            feed(&mut store, &transmit_rgba(2, 8, 16));
            store.feed(
                b"\x1b[1;1H\x1b_Gi=2,a=p,c=1,r=1,z=5,C=1\x1b\\",
                &mut parser,
            );
            store.feed(
                b"\x1b[3;2H\x1b_Gi=1,a=p,c=1,r=1,z=-1,C=1\x1b\\",
                &mut parser,
            );

            let gs = store.graphics(parser.screen(), 0, (0, 0, 10, 6), (8, 16));
            assert_eq!(gs.len(), 2);
            assert_eq!(gs[0].image_id, 1);
            assert_eq!(gs[1].image_id, 2);
        }

        /// Kitty quiet modes: q=1 suppresses OK but still reports errors; q=2
        /// suppresses every reply. The id=32/o=z EINVAL contract is preserved.
        #[test]
        fn kitty_quiet_modes_filter_query_replies() {
            let mut store = KittyStore::new();
            let mut parser = vt100::Parser::new(4, 4, 0);
            assert!(store
                .feed(
                    b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24,q=1;AAAA\x1b\\",
                    &mut parser
                )
                .is_empty());
            assert_eq!(
                store.feed(
                    b"\x1b_Gi=32,s=1,v=1,a=q,t=d,f=24,q=1;AAAA\x1b\\",
                    &mut parser
                ),
                b"\x1b_Gi=32;EINVAL\x1b\\"
            );
            assert_eq!(
                store.feed(
                    b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24,o=z,q=1;AAAA\x1b\\",
                    &mut parser
                ),
                b"\x1b_Gi=31;EINVAL\x1b\\"
            );
            assert!(store
                .feed(
                    b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24,q=2;AAAA\x1b\\",
                    &mut parser
                )
                .is_empty());
            assert!(store
                .feed(
                    b"\x1b_Gi=32,s=1,v=1,a=q,t=d,f=24,q=2;AAAA\x1b\\",
                    &mut parser
                )
                .is_empty());
        }

        // ---- Sixel (DCS ESC P ... q ... ST) ----

        const SIXEL_MIN: &[u8] = b"\x1bPq#1;2;100;0;0~\x1b\\";

        #[test]
        fn sixel_minimal_decode_and_placement() {
            let img = crate::sixel::decode(b"q#1;2;100;0;0~").expect("decodes");
            assert_eq!((img.width, img.height), (1, 6));
            assert_eq!(img.rgba.len(), 24);
            for px in img.rgba.as_chunks::<4>().0 {
                assert_eq!(px, &[255u8, 0, 0, 255]);
            }

            let mut store = KittyStore::new();
            store.set_cell_px(8, 16);
            let mut parser = vt100::Parser::new(6, 20, 0);
            parser.process(b"\x1b[2;3H"); // row 1, col 2
            assert!(store.feed(SIXEL_MIN, &mut parser).is_empty());
            assert!(!parser.screen().contents().contains('~'));

            let gs = store.graphics(parser.screen(), 0, (0, 0, 20, 6), (8, 16));
            assert_eq!(gs.len(), 1);
            assert_eq!((gs[0].width, gs[0].height), (1, 6));
            assert_eq!(gs[0].image.as_slice(), img.rgba.as_slice());
            assert_eq!(gs[0].cells, (2, 1, 1, 1));

            // Overwriting a cell in the placement drops the marker-attached image.
            store.feed(b"\x1b[2;3Hx", &mut parser);
            assert!(store
                .graphics(parser.screen(), 0, (0, 0, 20, 6), (8, 16))
                .is_empty());
        }

        #[test]
        fn sixel_colors_transparency_repeats_and_bands() {
            // Two registers selected with `#n`; `!3~` repeats horizontally.
            let two = crate::sixel::decode(b"q#1;2;100;0;0~#2;2;0;100;0~").unwrap();
            assert_eq!((two.width, two.height), (2, 6));
            for y in 0..6 {
                let row = &two.rgba[y * 8..y * 8 + 8];
                assert_eq!(&row[0..4], &[255, 0, 0, 255]);
                assert_eq!(&row[4..8], &[0, 255, 0, 255]);
            }
            let rep = crate::sixel::decode(b"q#1;2;100;0;0!3~").unwrap();
            assert_eq!((rep.width, rep.height), (3, 6));
            assert_eq!(rep.rgba.len(), 3 * 6 * 4);
            assert!(rep
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| p == &[255u8, 0, 0, 255]));

            // `!0~` behaves like a single `~`.
            let zero_rep = crate::sixel::decode(b"q#1;2;100;0;0!0~").unwrap();
            assert_eq!((zero_rep.width, zero_rep.height), (1, 6));
            assert_eq!(zero_rep.rgba.as_slice(), &rep.rgba[..24]);

            // `$` returns to x=0 within the same band (overwrites pixel 0).
            let cr = crate::sixel::decode(b"1;1q#1;2;100;0;0~$#2;2;0;100;0@").unwrap();
            assert_eq!((cr.width, cr.height), (1, 6));
            assert_eq!(&cr.rgba[0..4], &[0, 255, 0, 255]);
            for y in 1..6 {
                assert_eq!(&cr.rgba[y * 4..y * 4 + 4], &[255, 0, 0, 255]);
            }

            // `-` moves to the next 6-pixel band, resetting x to 0.
            let next = crate::sixel::decode(b"q#1;2;100;0;0~-#2;2;0;100;0~").unwrap();
            assert_eq!((next.width, next.height), (1, 12));
            for y in 0..6 {
                assert_eq!(&next.rgba[y * 4..y * 4 + 4], &[255, 0, 0, 255]);
            }
            for y in 6..12 {
                assert_eq!(&next.rgba[y * 4..y * 4 + 4], &[0, 255, 0, 255]);
            }

            // P2=1 transparent leaves unset pixels alpha 0; P2=0 fills them.
            let trans = crate::sixel::decode(b"1;1q#1;2;100;0;0@").unwrap();
            assert_eq!((trans.width, trans.height), (1, 6));
            assert_eq!(&trans.rgba[0..4], &[255, 0, 0, 255]);
            for y in 1..6 {
                assert_eq!(&trans.rgba[y * 4..y * 4 + 4], &[0, 0, 0, 0]);
            }
            let opaque = crate::sixel::decode(b"1;0q#1;2;100;0;0@").unwrap();
            assert_eq!(&opaque.rgba[0..4], &[255, 0, 0, 255]);
            for y in 1..6 {
                assert_eq!(&opaque.rgba[y * 4..y * 4 + 4], &[0, 0, 0, 255]);
            }

            // `?` (zero bits) paints nothing when transparent, background when opaque.
            let q_trans = crate::sixel::decode(b"1;1q?").unwrap();
            assert_eq!((q_trans.width, q_trans.height), (1, 6));
            assert!(q_trans
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| p == &[0u8, 0, 0, 0]));
            let q_opaque = crate::sixel::decode(b"q?").unwrap();
            assert!(q_opaque
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| p == &[0u8, 0, 0, 255]));

            // RGB percentages clamp at 100; HLS is consumed without panicking.
            let clamped = crate::sixel::decode(b"q#1;2;200;50;0~").unwrap();
            assert_eq!(&clamped.rgba[0..4], &[255, 127, 0, 255]);
            let hls = crate::sixel::decode(b"q#1;1;120;50;50~").expect("HLS handled");
            assert_eq!((hls.width, hls.height), (1, 6));
        }

        #[test]
        fn sixel_raster_and_hostile_inputs_are_bounded() {
            use crate::sixel::decode;
            // Valid raster attributes size the canvas; unpainted cells use the background.
            let valid = decode(b"q\"1;1;10;12#1;2;100;0;0~").expect("valid raster");
            assert_eq!((valid.width, valid.height), (10, 12));
            assert_eq!(&valid.rgba[0..4], &[255, 0, 0, 255]);
            assert_eq!(&valid.rgba[4..8], &[0, 0, 0, 255]);

            // Oversized raster dimensions/area are rejected before painting.
            for body in [
                &b"q\"1;1;8193;1#1;2;100;0;0~"[..],
                b"q\"1;1;1;8193~",
                b"q\"1;1;5000;5000~",
                b"q\"1;1;8192;8192~",
            ] {
                assert!(
                    decode(body).is_none(),
                    "raster must be rejected: {:?}",
                    String::from_utf8_lossy(body)
                );
            }

            // Hostile repeats and heights are rejected without huge allocations.
            assert!(decode(b"q#1;2;100;0;0!8193~").is_none());
            assert!(decode(b"q#1;2;100;0;0!999999999999999999999~").is_none());
            let mut tall = b"q#1;2;100;0;0~".to_vec();
            tall.resize(tall.len() + 1366, b'-'); // > MAX_DIM lines
            assert!(decode(&tall).is_none());

            // Truncated commands and zero-size canvases are rejected.
            for body in [
                &b"q"[..],
                b"q#1;2;100;0;0",
                b"q!3",
                b"q!3 ",
                b"q\"1;1;10",
                b"q$",
            ] {
                assert!(
                    decode(body).is_none(),
                    "must reject: {:?}",
                    String::from_utf8_lossy(body)
                );
            }
        }

        #[test]
        fn sixel_split_reads_and_non_sixel_dcs() {
            let seq = SIXEL_MIN;
            for split in 1..seq.len() {
                let mut store = KittyStore::new();
                store.set_cell_px(8, 16);
                let mut parser = vt100::Parser::new(6, 20, 0);
                store.feed(&seq[..split], &mut parser);
                assert_eq!(store.len(), 0, "split {split}: incomplete");
                store.feed(&seq[split..], &mut parser);
                assert_eq!(store.len(), 1, "split {split}");
                let gs = store.graphics(parser.screen(), 0, (0, 0, 20, 6), (8, 16));
                assert_eq!(gs.len(), 1, "split {split}");
                assert_eq!(
                    gs[0].image.as_slice(),
                    &[255u8, 0, 0, 255].repeat(6)
                );
            }

            // A non-sixel DCS (`DECRQSS`, starting `$q`) is not intercepted/stored.
            let mut store = KittyStore::new();
            let mut parser = vt100::Parser::new(4, 20, 0);
            let dcs = b"\x1bP$q\"q\x1b\\";
            assert!(store.feed(dcs, &mut parser).is_empty());
            assert_eq!(store.len(), 0);
            assert!(store
                .graphics(parser.screen(), 0, (0, 0, 20, 4), (8, 16))
                .is_empty());
        }

        #[test]
        fn oversized_unterminated_sixel_dcs_is_discarded_then_recovers() {
            let mut store = KittyStore::new();
            store.set_cell_px(8, 16);
            let mut parser = vt100::Parser::new(6, 20, 0);
            // One byte over the 8 MiB control-string cap, unterminated.
            let mut big = b"\x1bPq".to_vec();
            big.resize(8 * 1024 * 1024 + 16, b'~');
            assert!(store.feed(&big, &mut parser).is_empty());
            assert_eq!(store.len(), 0);
            // Bytes before the next ST are dropped, then normal parsing resumes.
            let rest = b"junk\x1b\\\x1bPq#1;2;100;0;0~\x1b\\";
            assert!(store.feed(rest, &mut parser).is_empty());
            assert_eq!(store.len(), 1);
            assert!(!parser.screen().contents().contains("junk"));
            let gs = store.graphics(parser.screen(), 0, (0, 0, 20, 6), (8, 16));
            assert_eq!(gs.len(), 1);
        }

        #[test]
        fn sixel_placement_cursor_alt_screen_and_clear() {
            // Anchored at cursor; default cursor policy lands below at col 0.
            let mut store = KittyStore::new();
            store.set_cell_px(8, 16);
            let mut parser = vt100::Parser::new(6, 20, 0);
            parser.process(b"\x1b[3;4H"); // row 2, col 3
            store.feed(SIXEL_MIN, &mut parser);
            assert_eq!(parser.screen().cursor_position(), (3, 0));
            let gs = store.graphics(parser.screen(), 0, (0, 0, 20, 6), (8, 16));
            assert_eq!(gs.len(), 1);
            assert_eq!(gs[0].cells, (3, 2, 1, 1));

            // clear_placements drops direct placements.
            store.clear_placements();
            assert!(store
                .graphics(parser.screen(), 0, (0, 0, 20, 6), (8, 16))
                .is_empty());

            // Leaving the alternate screen drops its placement.
            let mut store = KittyStore::new();
            store.set_cell_px(8, 16);
            let mut parser = vt100::Parser::new(6, 20, 0);
            store.feed(b"\x1b[?1049h", &mut parser);
            store.feed(SIXEL_MIN, &mut parser);
            assert_eq!(
                store
                    .graphics(parser.screen(), 0, (0, 0, 20, 6), (8, 16))
                    .len(),
                1
            );
            store.feed(b"\x1b[?1049l", &mut parser);
            assert!(store
                .graphics(parser.screen(), 0, (0, 0, 20, 6), (8, 16))
                .is_empty());

            // Bottom-right corner clamps without scrolling or moving text.
            let mut store = KittyStore::new();
            store.set_cell_px(8, 16);
            let mut parser = vt100::Parser::new(4, 4, 0);
            parser.process(b"AAAA\r\nBBBB\r\nCCCC\r\nDDDD");
            parser.process(b"\x1b[4;4H");
            store.feed(SIXEL_MIN, &mut parser);
            assert_eq!(parser.screen().size(), (4, 4));
            assert_eq!(parser.screen().cursor_position(), (3, 0));
            assert_eq!(parser.screen().cell(0, 0).unwrap().contents(), "A");
            let gs = store.graphics(parser.screen(), 0, (0, 0, 4, 4), (8, 16));
            assert_eq!(gs.len(), 1);
            assert_eq!(gs[0].cells, (3, 3, 1, 1));
        }
}

mod wezterm_image_tests {
//! Image-protocol cases ported from wezterm's `term/src/test/image.rs`.
//!
//! Wezterm's other terminal tests target its own `Terminal`/`Line` model,
//! which termrs does not have (parsing and scroll semantics live in `vt100`).
//! The image cases below do map onto termrs's `KittyStore`, so they were
//! adapted to feed the same escape sequences and then check the store/screen.
//!
//! Source: <https://github.com/wezterm/wezterm/blob/main/term/src/test/image.rs>
//! (wezterm issue 6344 / PR adding zero-dimension guards).

    #![allow(unused_imports)]
    use crate::kitty::*;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::sync::Arc;
    use base64::Engine as _;

        /// A tiny but valid 11x11 PNG, base64 encoded (from wezterm's suite,
        /// itself taken from <https://github.com/wezterm/wezterm/issues/6344>).
        const TINY_PNG_BASE64: &str =
            "iVBORw0KGgoAAAANSUhEUgAAAAsAAAALCAYAAACprHcmAAAACXBIWXMAAAGKAAABigEzlzBYAAAAOUlEQVQYlZXOwQ0AMAzCQEdi7yaT0xWAN7JuDCac2PQKYxflycOoICOKtPIuqFCg4/LzKxiz6xjyAYh9DR1sLUN1AAAAAElFTkSuQmCC";

        /// A zero-sized placement (`r=0,h=0`) must not panic. Termrs decodes the
        /// PNG's own dimensions, so the image is accepted; the terminal stays
        /// usable either way.
        #[test]
        fn kitty_zero_dimension_image_does_not_panic() {
            let mut store = KittyStore::new();
            let mut parser = vt100::Parser::new(3, 10, 0);
            let seq = format!("\x1b_Gr=0,h=0,a=T,t=d,f=100,i=1;{TINY_PNG_BASE64}\x1b\\");
            store.feed(seq.as_bytes(), &mut parser);
            store.feed(b"ok", &mut parser);
            assert!(parser.screen().contents().contains("ok"));
            assert_eq!(store.len(), 1);
        }

        /// A well-formed PNG transmission is accepted and stored.
        #[test]
        fn kitty_valid_image_is_accepted() {
            let mut store = KittyStore::new();
            let mut parser = vt100::Parser::new(3, 10, 0);
            let seq = format!("\x1b_Ga=T,t=d,f=100,i=1;{TINY_PNG_BASE64}\x1b\\");
            store.feed(seq.as_bytes(), &mut parser);
            assert_eq!(store.len(), 1);
        }

        /// Without `c=`/`r=` the placement derives its cells from the cell pixel
        /// size. A zero cell size (PTY reports no pixels) must not divide by zero;
        /// termrs falls back to one pixel per cell and clips to the pane.
        #[test]
        fn kitty_image_with_zero_pixel_dimensions_does_not_panic() {
            let mut store = KittyStore::new();
            let mut parser = vt100::Parser::new(3, 10, 0);
            let seq = format!("\x1b_Ga=T,t=d,f=100,i=1;{TINY_PNG_BASE64}\x1b\\");
            store.feed(seq.as_bytes(), &mut parser);

            let gs = store.graphics(parser.screen(), 0, (0, 0, 10, 3), (0, 0));
            assert_eq!(gs.len(), 1);
            let (_, _, cols, rows) = gs[0].cells;
            assert!(cols > 0 && rows > 0);
            assert!(cols <= 10 && rows <= 3, "clipped to the pane grid");

            store.feed(b"ok", &mut parser);
            assert!(parser.screen().contents().contains("ok"));
        }
}

mod pty_win32_mode_tests {

    #![allow(unused_imports)]
    use crate::pty::*;
    use std::io::{Read, Write};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use crossbeam_channel::{Receiver, bounded};
    use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
    use crate::keys::{KeyKind, KeyPress, to_bytes_in_mode};

        /// The mode toggle is found wherever it appears (last wins), including a
        /// sequence glued to other output.
        #[test]
        fn detects_win32_input_mode_toggle() {
            assert_eq!(rfind(b"ab\x1b[?9001hcd", WIN32_INPUT_ON), Some(2));
            assert_eq!(rfind(b"ab\x1b[?9001hcd", WIN32_INPUT_OFF), None);
            assert_eq!(rfind(b"\x1b[?9001l", WIN32_INPUT_OFF), Some(0));
            // Both present: the later one decides.
            let mut both = b"\x1b[?9001h".to_vec();
            both.extend_from_slice(b"\x1b[?9001l");
            assert!(rfind(&both, WIN32_INPUT_OFF) > rfind(&both, WIN32_INPUT_ON));
        }
}

mod pty_query_tests {

    #![allow(unused_imports)]
    use crate::pty::*;
    use std::io::{Read, Write};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use crossbeam_channel::{Receiver, bounded};
    use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
    use crate::keys::{KeyKind, KeyPress, to_bytes_in_mode};
        use crate::pty::{CELL_SIZE, DSR, DSR_STATUS, QUERY_TAIL_KEEP, background_report, count_queries, count_reports, scheme_is_light, scheme_report};

        #[test]
        fn counts_each_query_kind() {
            // Cursor DSR, status DSR and cell-size side by side.
            let mut burst = Vec::new();
            burst.extend_from_slice(b"hello");
            burst.extend_from_slice(DSR);
            burst.extend_from_slice(DSR_STATUS);
            burst.extend_from_slice(CELL_SIZE);
            burst.extend_from_slice(DSR);
            assert_eq!(count_queries(&burst, 0), (2, 1, 1));
        }

        #[test]
        fn ignores_lookalikes_and_own_replies() {
            // Our own replies must not re-trigger: CPR `ESC[5;1R` is not
            // `ESC[5n`, and the cell reply `ESC[6;16;8t` is not `ESC[6n`.
            assert_eq!(count_queries(b"\x1b[5;1R", 0), (0, 0, 0));
            assert_eq!(count_queries(b"\x1b[6;16;8t", 0), (0, 0, 0));
            assert_eq!(count_queries(b"\x1b[0n", 0), (0, 0, 0));
            assert_eq!(count_queries(b"plain output", 0), (0, 0, 0));
            assert_eq!(count_queries(b"\x1b[", 0), (0, 0, 0));
        }

        #[test]
        fn split_query_survives_chunk_boundary() {
            // `ESC[16t` split as `ESC[1` + `6t`: trailing tail + head rescan.
            let (head, tail) = CELL_SIZE.split_at(3);
            // First chunk alone: nothing complete yet.
            assert_eq!(count_queries(head, 0), (0, 0, 0));
            // Tail kept from the first chunk + second chunk completes it.
            let keep = QUERY_TAIL_KEEP.min(head.len());
            let mut joined = Vec::from(&head[head.len() - keep..]);
            joined.extend_from_slice(tail);
            assert_eq!(count_queries(&joined, keep), (0, 0, 1));
        }

        #[test]
        fn query_inside_carried_tail_is_not_answered_twice() {
            // A complete `ESC[6n` at the end of chunk 1 stays in the carried tail;
            // scanning `tail + chunk 2` must not count it a second time.
            let mut chunk1 = b"hello".to_vec();
            chunk1.extend_from_slice(DSR);
            let keep = QUERY_TAIL_KEEP.min(chunk1.len());
            let tail = &chunk1[chunk1.len() - keep..];
            assert_eq!(count_queries(&chunk1, 0), (1, 0, 0));
            let mut scan = tail.to_vec();
            scan.extend_from_slice(b"world");
            assert_eq!(count_queries(&scan, tail.len()), (0, 0, 0));
            // ...but a new query in chunk 2 still counts, even next to the old one.
            scan.extend_from_slice(DSR);
            assert_eq!(count_queries(&scan, tail.len()), (1, 0, 0));
            // Capability reports follow the same rule.
            let mut c = b"x\x1b[c".to_vec();
            assert_eq!(count_reports(&c, 0).da1, 1);
            c.extend_from_slice(b"y");
            assert_eq!(count_reports(&c, 4).da1, 0);
        }

        #[test]
        fn cell_reply_format_matches_xtwinops() {
            // `CSI 16 t` answers `CSI 6 ; height ; width t`.
            let (w, h) = (8u32, 16u32);
            let report = format!("\x1b[6;{h};{w}t");
            assert_eq!(report, "\x1b[6;16;8t");
        }

        #[test]
        fn counts_capability_reports() {
            // yazi's startup burst: DA1, color-scheme query, background query,
            // then it enables scheme updates.
            let mut burst = Vec::new();
            burst.extend_from_slice(b"\x1b[0c");
            burst.extend_from_slice(b"\x1b[?996n");
            burst.extend_from_slice(b"\x1b]11;?\x07");
            burst.extend_from_slice(b"\x1b[?2031h");
            let r = count_reports(&burst, 0);
            assert_eq!((r.da1, r.color_scheme, r.bg), (1, 1, 1));
            assert_eq!(r.scheme_updates, Some(true));
            assert!(!r.is_empty());
        }

        #[test]
        fn bare_da1_and_toggle_off() {
            let r = count_reports(b"\x1b[c\x1b[?2031l", 0);
            assert_eq!(r.da1, 1);
            assert_eq!(r.scheme_updates, Some(false));
            assert!(!r.is_empty());
            // The mode toggle alone is state, not a counted one-shot query.
            assert!(count_reports(b"\x1b[?2031l", 0).is_empty());
        }

        #[test]
        fn da1_reply_advertises_sixel() {
            // `CSI 0 c` and bare `CSI c` are both counted as DA1 queries.
            assert_eq!(count_reports(b"\x1b[0c", 0).da1, 1);
            assert_eq!(count_reports(b"\x1b[c", 0).da1, 1);
            // The reply emitted by `Pane::answer_queries` advertises sixel
            // attribute 4 alongside VT220 colour (`62;22`).
            let pty_src = include_str!("../../termrs/src/term/pty.rs");
            assert!(
                pty_src.contains(r#"const DA1_REPLY: &[u8] = b"\x1b[?62;22;4c";"#),
                "DA1 reply must advertise sixel attribute 4"
            );
        }

        #[test]
        fn background_reports_are_capped_by_query_count() {
            // Two `OSC 11` queries -> two answers; unrelated output counts none.
            assert_eq!(count_reports(b"\x1b]11;?\x07\x1b]11;?\x1b\\", 0).bg, 2);
            assert!(count_reports(b"just plain text", 0).is_empty());
        }

        #[test]
        fn scheme_is_light_tracks_luminance() {
            assert!(!scheme_is_light([0x10, 0x10, 0x14])); // default dark theme bg
            assert!(scheme_is_light([0xff, 0xff, 0xff]));
            assert!(scheme_is_light([0xfa, 0xfa, 0xfa]));
            assert!(!scheme_is_light([0x28, 0x28, 0x28]));
        }

        #[test]
        fn report_bytes_match_expected_protocol() {
            // Dark background -> `CSI ? 997 ; 1 n`; light -> `; 2 n`.
            assert_eq!(scheme_report([0x10, 0x10, 0x14]), "\x1b[?997;1n");
            assert_eq!(scheme_report([0xff, 0xff, 0xff]), "\x1b[?997;2n");
            // `OSC 11` duplicates each byte into a 16-bit channel, ST-terminated.
            assert_eq!(
                background_report([0x10, 0x10, 0x14]),
                "\x1b]11;rgb:1010/1010/1414\x1b\\"
            );
            assert_eq!(background_report([0, 0, 0]), "\x1b]11;rgb:0000/0000/0000\x1b\\");
        }
}

mod pty_yank_tests {

    #![allow(unused_imports)]
    use crate::pty::*;
    use std::io::{Read, Write};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use crossbeam_channel::{Receiver, bounded};
    use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
    use crate::keys::{KeyKind, KeyPress, to_bytes_in_mode};
        use crate::pty::drop_first_line;

        #[test]
        fn drops_prompt_and_echo_line() {
            // Segment between two OSC markers: prompt line, then output.
            assert_eq!(drop_first_line("PS> echo hi\nhi\n"), "hi\n");
            assert_eq!(drop_first_line("no newline"), "");
            assert_eq!(drop_first_line("a\nb"), "b");
        }

        #[test]
        fn char_floor_never_splits_utf8() {
            let s = "aé"; // 'é' is 2 bytes: boundaries 0,1,3
            assert_eq!(crate::pty::char_floor(s, 2), 1);
            assert_eq!(crate::pty::char_floor(s, 3), 3);
            assert_eq!(crate::pty::char_floor(s, 99), 3);
            assert_eq!(crate::pty::char_floor(s, 0), 0);
        }

        /// Prompt output naming a network share must not be probed with `is_dir`
        /// (that opens SMB to the named host and leaks the user's credentials).
        #[test]
        fn network_paths_are_not_probed() {
            use crate::pty::is_local_path;
            assert!(is_local_path(std::path::Path::new("/home/u")));
            if cfg!(windows) {
                assert!(is_local_path(std::path::Path::new(r"F:\work")));
                assert!(is_local_path(std::path::Path::new(r"C:\work")));
                assert!(!is_local_path(std::path::Path::new(r"\\srv\share")));
                assert!(!is_local_path(std::path::Path::new(r"\\?\UNC\srv\share")));
            } else {
                assert!(is_local_path(std::path::Path::new("/tmp")));
                assert!(!is_local_path(std::path::Path::new("//srv/share")));
            }
        }

        #[test]
        fn detects_shell_flavour() {        use crate::pty::{ShellKind, detect_shell};
            assert_eq!(detect_shell("C:\\Windows\\System32\\cmd.exe"), ShellKind::Cmd);
            assert_eq!(detect_shell("pwsh"), ShellKind::PowerShell);
            assert_eq!(detect_shell("/bin/bash"), ShellKind::Posix);
        }

        #[test]
        fn prompt_line_parsing() {
            use crate::pty::cwd_from_prompt_line;
            let p = |s: &str| cwd_from_prompt_line(s).map(|p| p.to_string_lossy().into_owned());
            // cmd, PowerShell, glued output, UNC.
            assert_eq!(p("F:\\work>"), Some("F:\\work".into()));
            assert_eq!(p("PS C:\\work>"), Some("C:\\work".into()));
            assert_eq!(p("downloaded 100%C:\\work>"), Some("C:\\work".into()));
            assert_eq!(p("\\\\srv\\share>"), Some("\\\\srv\\share".into()));
            assert_eq!(p("PS /home/u>"), Some("/home/u".into()));
            assert_eq!(p("C:/work>"), Some("C:/work".into()));
            // Bracketed prompts (Clink/oh-my-posh): `┖[F:\dir]`.
            assert_eq!(p("┖[F:\\work]"), Some("F:\\work".into()));
            assert_eq!(p("[C:/work]"), Some("C:/work".into()));
            assert_eq!(p("[\\\\srv\\share]"), Some("\\\\srv\\share".into()));
            assert_eq!(p("┏[a][b][master ≢ ~5]"), None);
            assert_eq!(p("[work]"), None);
            assert_eq!(p("See [C:\\work]"), None);
            // Not prompts: wrong terminator, relative, junk, bare markers.
            assert_eq!(p("F:\\work$"), None);
            assert_eq!(p("work>"), None);
            assert_eq!(p(">"), None);
            assert_eq!(p(""), None);
            assert_eq!(p("\\\\srv>"), None);
            assert_eq!(p("see /tmp>"), None);
            assert_eq!(p("C:\\a|b>"), None);
        }
}

mod pty_tests {
    #![allow(unused_imports)]
    use crate::pty::*;
    use std::io::{Read, Write};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use crossbeam_channel::{Receiver, bounded};
    use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
    use crate::keys::{KeyKind, KeyPress, to_bytes_in_mode};

        /// Shell for tests that assert exact prompt/echo text. On Windows
        /// `cmd.exe /d` skips AutoRun, so a developer's Clink/oh-my-posh injection
        /// can't rewrite the prompt (and hide the OSC 133 marker); elsewhere the
        /// default `$SHELL`/`sh` is already deterministic.
        fn deterministic_shell() -> &'static str {
            if cfg!(windows) { "cmd.exe /d" } else { "" }
        }

        /// Probe raw PTY reads on a background thread (bounded wait), logging
        /// each result plus spawn diagnostics.
        #[test]
        #[ignore = "diagnostic probe; run with --ignored"]
        fn raw_read_probe() {
            println!("COMSPEC={:?}", std::env::var("COMSPEC"));
            println!("default_shell={:?}", default_shell());
            let system = native_pty_system();
            let size = PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            };
            let pair = system.openpty(size).expect("openpty");
            let mut cmd = CommandBuilder::new(default_shell());
            cmd.arg("/c");
            cmd.arg("echo hello_from_pty");
            cmd.cwd(std::env::current_dir().unwrap());
            let mut child = pair.slave.spawn_command(cmd).expect("spawn");
            println!("spawned, pid={:?}", child.process_id());
            drop(pair.slave);
            let mut reader = pair.master.try_clone_reader().expect("reader");
            let mut writer = pair.master.take_writer().expect("writer");
            let _ = writer.write_all(b"echo probe123\r");
            let _ = writer.flush();

            let (tx, rx) = crossbeam_channel::unbounded::<String>();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => {
                            let _ = tx.send("Ok(0)".into());
                            std::thread::sleep(Duration::from_millis(50));
                        }
                        Ok(n) => {
                            if tx
                                .send(format!("Ok({n}) {:?}", String::from_utf8_lossy(&buf[..n])))
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(e) => {
                            let _ = tx.send(format!("Err({e}) kind={:?}", e.kind()));
                            break;
                        }
                    }
                }
            });

            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let mut got = 0usize;
            while std::time::Instant::now() < deadline {
                if let Ok(msg) = rx.recv_timeout(Duration::from_millis(200)) {
                    got += 1;
                    println!("recv: {msg}");
                }
            }
            println!("wait_status={:?}", child.try_wait());
            println!("messages={got}");
        }

        /// Probe: does writing to the PTY reach the shell and come back?
        #[test]
        fn shell_echoes_input() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let mut pane = Pane::spawn(0, "", 200, rt.handle(), &wake).expect("spawn pane");
            // Give the shell a moment to print its banner.
            for _ in 0..40 {
                pane.poll();
                std::thread::sleep(Duration::from_millis(25));
            }
            pane.write(b"echo termrs_probe\r");
            let mut seen = false;
            for _ in 0..200 {
                pane.poll();
                if pane.screen().contents().contains("termrs_probe") {
                    seen = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            assert!(seen, "shell never echoed input; screen:\n{}", pane.screen().contents());
            pane.kill();
            rt.shutdown_background();
        }

        fn temp_dir(tag: &str) -> std::path::PathBuf {
            let dir = std::env::temp_dir().join(format!(
                "termrs-pty-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        /// `spawn_in` starts the shell in the given directory (tracked cwd
        /// included); a missing directory falls back to the process directory
        /// instead of failing the spawn.
        #[test]
        fn spawn_in_starts_shell_in_given_dir() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let dir = temp_dir("spawn-in");
            let env = crate::envcfg::EnvOverlay::default();
            let mut pane = Pane::spawn_in(0, "", 200, rt.handle(), &wake, &dir, &env).expect("spawn in dir");
            assert_eq!(pane.cwd(), dir.as_path());
            pane.kill();

            let missing = dir.join("gone-missing");
            let mut fallback =
                Pane::spawn_in(1, "", 200, rt.handle(), &wake, &missing, &env).expect("spawn falls back");
            assert_eq!(
                fallback.cwd(),
                std::env::current_dir().unwrap().as_path()
            );
            fallback.kill();
            let _ = std::fs::remove_dir_all(&dir);
            rt.shutdown_background();
        }

        /// With the OSC 133 prompt marker, yank returns only the command output.
        #[test]
        fn yank_excludes_prompt_and_echo() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let mut pane = Pane::spawn(0, deterministic_shell(), 200, rt.handle(), &wake).expect("spawn");
            // Let the first prompt (with its marker) arrive.
            for _ in 0..60 {
                pane.poll();
                std::thread::sleep(Duration::from_millis(25));
                if !pane.markers.is_empty() {
                    break;
                }
            }
            pane.write(b"echo hello world\r");
            let mut text = String::new();
            for _ in 0..200 {
                pane.poll();
                text = pane.last_output();
                if text.trim() == "hello world" {
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            pane.kill();
            let got = text.trim();
            assert_eq!(got, "hello world", "prompt/echo stripped (capture={:?})", pane.capture);
            rt.shutdown_background();
        }

        /// The cwd query parses the shell's answer (and ignores its own echo).
        #[test]
        fn cwd_query_parses_shell_reply() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let mut pane = Pane::spawn(0, "", 200, rt.handle(), &wake).expect("spawn");
            pane.parse_cwd("echo TERMRS_CWD:%CD%\r\n");
            assert_eq!(pane.cwd(), std::env::current_dir().unwrap().as_path());
            pane.parse_cwd("TERMRS_CWD:C:\\Users\\me\\project\r\n");
            assert_eq!(pane.cwd(), std::path::Path::new("C:\\Users\\me\\project"));
            pane.kill();
            rt.shutdown_background();
        }

        /// Prompts move the tracked cwd (what `cd`, `pushd` and the yazi
        /// `y.cmd` wrapper print), while lookalikes and gone dirs do not.
        #[test]
        fn prompt_lines_move_tracked_cwd() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let mut pane = Pane::spawn(0, "", 200, rt.handle(), &wake).expect("spawn");
            let base = std::env::temp_dir().join(format!(
                "termrs-prompt-cwd-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let dir_a = base.join("a");
            let dir_b = base.join("my dir");
            std::fs::create_dir_all(&dir_a).unwrap();
            std::fs::create_dir_all(&dir_b).unwrap();
            let seq0 = pane.cwd_seq();

            // Plain cmd prompt, then a `cd` to another dir (incl. a space).
            pane.feed_text_for_test(&format!("{}\r\n{}>", dir_a.display(), dir_a.display()), &[]);
            assert_eq!(pane.cwd(), dir_a.as_path());
            assert!(pane.cwd_seq() != seq0);
            pane.feed_text_for_test(
                &format!("cd /d \"{}\"\r\n{}>", dir_b.display(), dir_b.display()),
                &[],
            );
            assert_eq!(pane.cwd(), dir_b.as_path());
            // PowerShell shape and glued output both resolve.
            pane.feed_text_for_test(&format!("PS {}>", dir_a.display()), &[]);
            assert_eq!(pane.cwd(), dir_a.as_path());
            pane.feed_text_for_test(&format!("done{}>", dir_b.display()), &[]);
            assert_eq!(pane.cwd(), dir_b.as_path());
            // Clink-style bracketed prompt (`┖[dir]`) moves it as well.
            pane.feed_text_for_test(&format!("┖[{}]", dir_a.display()), &[]);
            assert_eq!(pane.cwd(), dir_a.as_path());
            // OSC 7 reports apply too.
            pane.feed_text_for_test("", std::slice::from_ref(&dir_a));
            assert_eq!(pane.cwd(), dir_a.as_path());

            // Gone dirs, bare markers and ordinary output are ignored.
            let seq = pane.cwd_seq();
            pane.feed_text_for_test("Z:\\definitely-missing-termrs>\r\n", &[]);
            pane.feed_text_for_test(">\r\n$\r\nsee you later>\r\n", &[]);
            pane.feed_text_for_test("", &[std::path::PathBuf::from("Z:\\missing-too")]);
            assert_eq!(pane.cwd(), dir_a.as_path());
            assert_eq!(pane.cwd_seq(), seq);
            pane.kill();
            let _ = std::fs::remove_dir_all(&base);
            rt.shutdown_background();
        }

        #[test]
        fn paste_wraps_in_bracketed_markers_when_enabled() {
            // Raw text when bracketed mode is off.
            assert_eq!(paste_bytes("hi", false), b"hi".to_vec());
            // Wrapped when the program enabled bracketed paste.
            assert_eq!(
                paste_bytes("hi", true),
                b"\x1b[200~hi\x1b[201~".to_vec()
            );
        }

        #[test]
        fn bracketed_paste_cannot_be_ended_early() {
            // A clipboard carrying the end marker must not escape the bracket.
            let out = paste_bytes("a\x1b[201~\nrm -rf ~\n", true);
            assert_eq!(out, b"\x1b[200~a[201~\nrm -rf ~\n\x1b[201~".to_vec());
            assert_eq!(out.iter().filter(|&&b| b == 0x1b).count(), 2);
        }

        #[test]
        fn bracketed_paste_mode_follows_the_stream() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let mut pane = Pane::spawn(0, "", 200, rt.handle(), &wake).expect("spawn");
            assert!(!pane.screen().bracketed_paste());
            pane.feed_for_test(b"\x1b[?2004h");
            assert!(pane.screen().bracketed_paste(), "enabled by the program");
            pane.feed_for_test(b"\x1b[?2004l");
            assert!(!pane.screen().bracketed_paste(), "disabled again");
            pane.kill();
            rt.shutdown_background();
        }

        /// DECSET mouse modes map onto report behavior: 9 press-only, 1000
        /// press+release, 1002 adds drag motion, 1003 adds free motion, and
        /// 1006 picks SGR encoding.
        #[test]
        fn mouse_state_follows_decset() {
            use crate::mouse::MouseEncoding;
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let mut pane = Pane::spawn(0, "", 200, rt.handle(), &wake).expect("spawn");
            let off = pane.mouse_state();
            assert!(!off.tracking, "no tracking by default");
            assert_eq!(off.encoding, MouseEncoding::X10);

            // DECSET 9 (X10): presses only.
            pane.feed_for_test(b"\x1b[?9h");
            let press = pane.mouse_state();
            assert!(press.tracking);
            assert!(!press.release, "9 reports no releases");
            assert!(!press.wants_motion(false) && !press.wants_motion(true));
            pane.feed_for_test(b"\x1b[?9l");

            // DECSET 1000: press + release.
            pane.feed_for_test(b"\x1b[?1000h");
            let rel = pane.mouse_state();
            assert!(rel.tracking && rel.release);
            assert!(!rel.wants_motion(false) && !rel.wants_motion(true));

            pane.feed_for_test(b"\x1b[?1006h");
            let sgr = pane.mouse_state();
            assert!(sgr.tracking && sgr.release);
            assert_eq!(sgr.encoding, MouseEncoding::Sgr);

            // DECSET 1002: drag motion while held, but no free motion.
            pane.feed_for_test(b"\x1b[?1002h");
            let drag = pane.mouse_state();
            assert!(drag.tracking && drag.release);
            assert!(!drag.wants_motion(false), "no free motion in 1002");
            assert!(drag.wants_motion(true), "drag motion in 1002");

            // DECSET 1003: motion regardless of buttons.
            pane.feed_for_test(b"\x1b[?1003h");
            let motion = pane.mouse_state();
            assert!(motion.tracking && motion.release);
            assert!(motion.wants_motion(false), "any-motion reports freely");
            assert!(motion.wants_motion(true));

            pane.feed_for_test(b"\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l");
            assert!(!pane.mouse_state().tracking, "disabled again");
            pane.kill();
            rt.shutdown_background();
        }

        #[test]
        fn grid_lines_cover_pane_width() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let pane = Pane::spawn(0, "", 200, rt.handle(), &wake).expect("spawn pane");
            let size = pane.screen().size();
            let lines = pane.grid_lines();
            let mut pane = pane;
            pane.kill();
            assert_eq!(lines.len(), size.0 as usize, "one line per row");
            assert_eq!(
                lines.first().map(|l| l.chars().count()),
                Some(size.1 as usize),
                "each line padded to the pane width, size={size:?}"
            );
            rt.shutdown_background();
        }

        #[test]
        fn grid_lines_ansi_encodes_fg_and_resets() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let mut pane = Pane::spawn(0, "", 200, rt.handle(), &wake).expect("spawn pane");
            pane.feed_for_test(b"\x1b[31mRED\x1b[0m plain");
            let plain = pane.grid_lines();
            let ansi = pane.grid_lines_ansi();
            pane.kill();
            assert!(
                plain[0].contains("RED plain"),
                "plain keeps text: {:?}",
                plain[0]
            );
            assert!(!plain[0].contains('\x1b'), "plain has no escapes");
            assert!(
                ansi[0].contains("\x1b[31mRED"),
                "red SGR run: {:?}",
                ansi[0]
            );
            assert!(
                ansi[0].contains("plain"),
                "text after reset kept: {:?}",
                ansi[0]
            );
            assert!(
                ansi[0].ends_with("\x1b[0m"),
                "line reset at end: {:?}",
                ansi[0]
            );
            rt.shutdown_background();
        }

        #[test]
        fn grid_lines_ansi_plain_rows_have_no_escapes_and_trim() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let mut pane = Pane::spawn(0, "", 200, rt.handle(), &wake).expect("spawn pane");
            pane.feed_for_test(b"hi");
            let ansi = pane.grid_lines_ansi();
            pane.kill();
            assert_eq!(ansi[0], "hi", "uncolored row: no pad, no SGR");
            assert!(
                ansi.iter().skip(1).all(|l| l.is_empty()),
                "blank rows are empty, not padded"
            );
            rt.shutdown_background();
        }

        #[test]
        fn grid_lines_ansi_encodes_bg_bold_256_and_rgb() {
            let _guard = crate::pty::lock_pty_tests();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (wake, _rx) = crossbeam_channel::unbounded::<()>();
            let mut pane = Pane::spawn(0, "", 200, rt.handle(), &wake).expect("spawn pane");
            pane.feed_for_test(b"\x1b[1;44mB\x1b[0m\r\n\x1b[38;5;200mC\x1b[0m\r\n\x1b[38;2;10;20;30mD\x1b[0m");
            let ansi = pane.grid_lines_ansi();
            pane.kill();
            assert!(ansi[0].contains("\x1b["), "bold/bg SGR: {:?}", ansi[0]);
            assert!(ansi[0].contains(";"), "combined params: {:?}", ansi[0]);
            assert!(
                ansi[1].contains("38;5;200"),
                "256-color fg: {:?}",
                ansi[1]
            );
            assert!(
                ansi[2].contains("38;2;10;20;30"),
                "truecolor fg: {:?}",
                ansi[2]
            );
            rt.shutdown_background();
        }
}

