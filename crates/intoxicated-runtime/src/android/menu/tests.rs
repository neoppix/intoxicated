use super::*;

fn menu() -> Menu {
    Menu {
        page: 0,
        at: Some((100.0, 50.0)),
        scale: 1.0,
        scroll: 0.0,
        scroll_most: 0.0,
        hits: Vec::new(),
        hover: None,
        inside: false,
        held: None,
        buttons: 0,
        dirty: false,
        unsaved: None,
        fps: 0,
        fps_from: None,
        fonts: None,
    }
}

fn drawn(m: &mut Menu) -> Vec<u32> {
    let mut c = Canvas::new(W, H, m.scale, None);
    m.draw(&mut c);
    c.pixels
}

fn middle(m: &Menu, act: impl Fn(&Act) -> bool) -> (f32, f32) {
    let (r, _) = m.hits.iter().find(|(_, a)| act(a)).expect("it is on the page");
    let (x, y) = m.at.unwrap();
    (x + (r.x + r.w * 0.5) * m.scale, y + (r.y + r.h * 0.5) * m.scale)
}

#[test]
fn every_page_draws_and_its_controls_are_on_the_panel() {
    assert_eq!(EFFECTS.len(), EFFECTS_N);
    let mut m = menu();
    for page in 0..PAGES {
        m.page = page;
        for scale in [1.0, 1.3333, 2.0] {
            m.scale = scale;
            assert_eq!(drawn(&mut m).len(), (W * scale).round() as usize * (H * scale).round() as usize);
        }
        for (r, a) in &m.hits {
            assert!(r.x >= 0.0 && r.y >= 0.0 && r.x + r.w <= W && r.y + r.h <= H, "{page} {a:?} {r:?}");
        }
        assert!(!page_name(page).is_empty());
    }
}

#[test]
fn a_slider_steps_over_its_range_and_no_further() {
    // The lens' vignette; nothing else in the tests changes it by the menu.
    let f = EFFECTS.iter().position(|e| e.name == "lens").unwrap();
    let k = EFFECTS[f].knobs.iter().position(|k| k.name == "vignette").unwrap();
    let v = Val::Knob(f, k, 0);
    let was = get(v);
    let mut m = menu();
    m.page = f + 2;
    drawn(&mut m);
    let (x, y) = middle(&m, |a| matches!(a, Act::Slide(s, ..) if *s == v));
    assert!(m.button_event(1, true, x, y));
    assert_eq!(get(v), 0.5);
    // Held, it follows the pointer off the panel too.
    assert!(m.motion(5000.0, -80.0, false, (1920, 1080)));
    assert_eq!(get(v), 1.0);
    assert!(m.motion(0.0, 0.0, false, (1920, 1080)));
    assert_eq!(get(v), 0.0);
    assert!(m.button_event(1, false, 0.0, 0.0));
    assert!(m.unsaved.is_some() && m.held.is_none());
    set(v, was);
}

#[test]
fn the_mouse_is_the_menus_on_the_panel_and_the_games_elsewhere() {
    let mut m = menu();
    drawn(&mut m);
    let screen = (1920, 1080);
    assert!(!m.motion(10.0, 10.0, false, screen));
    assert!(!m.button_event(1, true, 10.0, 10.0));
    assert!(!m.button_event(1, false, 200.0, 200.0), "pressed on the game, released over the panel");
    assert!(m.motion(200.0, 200.0, false, screen));
    assert!(!m.motion(200.0, 200.0, true, screen), "a camera drag goes on over the panel");
    assert!(m.button_event(3, true, 200.0, 200.0));
    assert!(m.motion(10.0, 10.0, false, screen));
    assert!(m.button_event(3, false, 10.0, 10.0));
    assert!(!m.wheel(10.0, 10.0, 1.0) && m.wheel(200.0, 200.0, 1.0));
}

#[test]
fn the_panel_moves_by_its_title_and_stays_on_the_screen() {
    let mut m = menu();
    drawn(&mut m);
    assert!(m.button_event(1, true, 300.0, 60.0));
    m.motion(350.0, 90.0, false, (1920, 1080));
    assert_eq!(m.at, Some((150.0, 80.0)));
    m.motion(9000.0, -9000.0, false, (1920, 1080));
    assert_eq!(m.at, Some((1920.0 - W, 0.0)));
}

#[test]
fn the_panel_fits_every_window() {
    assert_eq!(scale_for((1920, 1080)), 1.0);
    assert!((scale_for((3440, 1440)) - 4.0 / 3.0).abs() < 1e-3);
    for size in [(800, 600), (1280, 720), (720, 1280)] {
        let s = scale_for(size);
        assert!(W * s <= size.0 as f32 && H * s <= size.1 as f32, "{size:?} {s}");
    }
}

#[test]
fn a_long_page_scrolls_and_what_is_cut_off_cannot_be_clicked() {
    let mut m = menu();
    m.page = 2;
    drawn(&mut m);
    assert!(m.scroll_most > 0.0);
    assert!(m.wheel(400.0, 300.0, -100.0));
    assert_eq!(m.scroll, m.scroll_most);
    drawn(&mut m);
    for (r, a) in m.hits.iter().filter(|(_, a)| matches!(a, Act::Slide(..) | Act::Look(..))) {
        assert!(r.y >= HEAD && r.y + r.h <= H - FOOT, "{a:?} {r:?}");
    }
}

#[test]
fn the_saved_file_comes_back_as_it_was_and_only_for_the_same_launch() {
    let env = |pairs: &[(&str, &str)]| launch_settings(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    let launch = env(&[
        ("INTOXICATED_SHADERS_MODE", "showcase"),
        ("INTOXICATED_RT", "1"),
        ("INTOXICATED_RT_DUMP", "/tmp/x"),
        ("INTOXICATED_REPO", "/x"),
        ("INTOXICATED_SSR", " "),
        ("HOME", "/h"),
    ]);
    assert_eq!(launch.keys().collect::<Vec<_>>(), ["INTOXICATED_RT", "INTOXICATED_SHADERS_MODE"]);
    let doc = document(&launch);
    for fx in EFFECTS {
        for k in fx.knobs {
            let text = doc["effects"][fx.name]["values"][k.name].as_str().unwrap();
            assert_eq!(k.show(k.parse(text).unwrap()), text, "{} {}", fx.name, k.name);
        }
    }
    assert_eq!(apply(&doc, &env(&[("INTOXICATED_SHADERS_MODE", "cinematic")])), None);
    assert_eq!(apply(&serde_json::json!({ "version": 2 }), &launch), None);
}

#[test]
fn pixels_are_packed_as_each_swapchain_format_stores_them() {
    let red = 0xff0000;
    assert_eq!(overlay::packer(44).unwrap()(red).to_le_bytes(), [0, 0, 255, 255]);
    assert_eq!(overlay::packer(37).unwrap()(red).to_le_bytes(), [255, 0, 0, 255]);
    assert_eq!(overlay::packer(58).unwrap()(red), 3 << 30 | 1023 << 20);
    assert_eq!(overlay::packer(64).unwrap()(red), 3 << 30 | 1023);
    assert!(overlay::packer(97).is_none());
}

#[test]
fn nothing_is_drawn_outside_the_clip() {
    let mut c = Canvas::new(30.0, 30.0, 4.0 / 3.0, None);
    c.clip = Rect::new(0.0, 0.0, 30.0, 15.0);
    c.round(Rect::new(2.0, 10.0, 12.0, 12.0), 6.0, 0xffffff);
    c.round(Rect::new(2.0, 20.0, 8.0, 8.0), 4.0, 0xffffff);
    c.fill(Rect::new(0.0, 25.0, 30.0, 2.0), 0xffffff);
    assert!(c.pixels[..20 * 40].iter().any(|p| *p != 0));
    assert!(c.pixels[20 * 40..].iter().all(|p| *p == 0));
}

#[test]
fn boxes_have_whole_edges_and_smooth_corners() {
    let mut c = Canvas::new(20.0, 20.0, 1.0, None);
    c.fill(Rect::new(2.0, 2.0, 4.0, 1.0), 0xffffff);
    assert_eq!(c.pixels.iter().filter(|p| **p == 0xffffff).count(), 4);
    let mut c = Canvas::new(20.0, 20.0, 1.0, None);
    c.round(Rect::new(0.0, 0.0, 20.0, 20.0), 6.0, 0xffffff);
    assert_eq!((c.pixels[0], c.pixels[10 * 20 + 10]), (0, 0xffffff));
    assert!(c.pixels.iter().any(|p| *p != 0 && *p != 0xffffff));
}

/// Every page as a picture, to look at: `INTOXICATED_APK` names the APK the
/// typeface comes from, `MENU_PICTURES` the folder.
#[test]
#[ignore = "writes pictures"]
fn pictures() {
    let dir = std::path::PathBuf::from(std::env::var("MENU_PICTURES").unwrap());
    crate::android::assets::register_apk(std::path::Path::new(&std::env::var("INTOXICATED_APK").unwrap())).unwrap();
    ssr::control_verb("shaders", &["mode", "showcase"]);
    for fx in EFFECTS {
        fx.apply_look(fx.looks[0].name);
    }
    let mut fonts = Fonts::load().unwrap();
    let mut m = menu();
    m.scale = 4.0 / 3.0;
    m.fps = 143;
    for page in 0..PAGES {
        m.page = page;
        let mut c = Canvas::new(W, H, m.scale, Some(&mut fonts));
        let started = Instant::now();
        m.draw(&mut c);
        println!("page {page}: {:?}", started.elapsed());
        let bytes: Vec<u8> = c.pixels.iter().flat_map(|p| p.to_le_bytes()).collect();
        let png = crate::android::frame_capture::encode_png(&bytes, c.w as u32, c.h as u32, 44).unwrap();
        std::fs::write(dir.join(format!("page{page}.png")), png).unwrap();
    }
}

#[test]
fn the_two_pictures_are_joined_and_come_back_from_the_file() {
    use compare::{decode, encode, joined, Picture};
    let flat = |w: usize, h: usize, c: u32| Picture { w, h, pixels: vec![c; w * h] };
    // Side by side, off first; a very wide window one above the other.
    let (w, h, p) = joined(&flat(160, 90, 0x102030), &flat(160, 90, 0xc0d0e0), None).unwrap();
    assert_eq!((w, h), (324, 90));
    assert_eq!((p[89 * w], p[89 * w + 160], p[89 * w + 323]), (0x102030, BACK, 0xc0d0e0));
    let (w, h, p) = joined(&flat(3440, 1440, 0x102030), &flat(3440, 1440, 0xc0d0e0), None).unwrap();
    assert!(w * h <= 4_020_000 && h > w * 2 / 3, "{w}x{h}");
    assert_eq!((p[w * h / 2 - 3 * w], p[w * h - 1]), (0x102030, 0xc0d0e0));
    assert!(joined(&flat(4, 4, 0), &flat(5, 4, 0), None).is_err());
    // The screenshot's own file read back.
    let bytes: Vec<u8> = (0..70 * 40 * 4).map(|i| (i * 7 % 251) as u8).collect();
    let shot = decode(&crate::android::frame_capture::encode_png(&bytes, 70, 40, 37).unwrap()).unwrap();
    assert_eq!((shot.w, shot.h, shot.pixels[1]), (70, 40, u32::from_be_bytes([0, bytes[4], bytes[5], bytes[6]])));
    assert!(decode(b"no").is_err());
    // Ours, by the known sum of an empty IEND and its size.
    let png = encode(70, 40, &shot.pixels);
    assert!(png.ends_with(&[0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82]));
    if let Ok(dir) = std::env::var("MENU_PICTURES") {
        std::fs::write(std::path::Path::new(&dir).join("compare.png"), &png).unwrap();
    }
}

#[test]
fn the_comparison_s_key_is_chosen_and_kept_from_the_game() {
    use compare::{ask, asking, key, key_event, key_name, set_key, Key};
    let was = key();
    set_key(0);
    let (k, other) = (u64::from(b'k'), u64::from(b'w'));
    assert_eq!(key_event(true, k, 0, false), Key::Pass, "none chosen");
    ask(true);
    assert_eq!(key_event(true, k, 0, false), Key::Chosen);
    assert_eq!(key_event(true, k, 0, false), Key::Kept, "its repeat takes no picture");
    assert_eq!(key_event(false, k, 0, false), Key::Kept);
    assert!(!asking() && key() == k);
    assert_eq!(key_event(true, other, 0, false), Key::Pass);
    assert_eq!(key_event(true, k, 0, true), Key::Pass, "typed into a text box");
    assert_eq!(key_event(false, k, 0, true), Key::Pass);
    assert_eq!(key_event(true, k, 0, false), Key::Take);
    assert_eq!(key_event(true, k, 0, false), Key::Kept);
    assert_eq!(key_event(false, k, 0, false), Key::Kept);
    // Escape keeps it, Delete takes it away.
    for (sym, then) in [(0xff1b, k), (0xffff, 0)] {
        ask(true);
        assert_eq!(key_event(true, sym, 0, false), Key::Chosen);
        assert_eq!(key_event(false, sym, 0, false), Key::Kept);
        assert_eq!(key(), then);
    }
    for (sym, name) in [(0, "None"), (k, "K"), (0xffbe, "F1"), (0xffb7, "Numpad 7"), (0xf6, "\u{d6}"), (0xffe4, "Right Ctrl")] {
        assert_eq!(key_name(sym), name);
    }
    set_key(was);
}
