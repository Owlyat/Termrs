    use super::*;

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


