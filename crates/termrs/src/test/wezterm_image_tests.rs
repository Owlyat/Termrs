//! Image-protocol cases ported from wezterm's `term/src/test/image.rs`.
//!
//! Wezterm's other terminal tests target its own `Terminal`/`Line` model,
//! which termrs does not have (parsing and scroll semantics live in `vt100`).
//! The image cases below do map onto termrs's `KittyStore`, so they were
//! adapted to feed the same escape sequences and then check the store/screen.
//!
//! Source: <https://github.com/wezterm/wezterm/blob/main/term/src/test/image.rs>
//! (wezterm issue 6344 / PR adding zero-dimension guards).

    use super::*;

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
