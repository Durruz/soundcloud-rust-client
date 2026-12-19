//! System tray icon, menu actions and global media keys.
//!
//! Runs entirely on a background thread; user actions are delivered to the
//! GUI thread as `Msg::Tray(action)` over an mpsc channel.

use std::sync::mpsc;

use crate::Msg;

/// 32×32 RGBA app icon: SoundCloud-orange rounded square with a white play
/// triangle. Generated in code so the build needs no binary assets.
pub fn app_icon_rgba() -> (u32, u32, Vec<u8>) {
    let size: u32 = 32;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let orange = [255u8, 85, 0];
    let white = [255u8, 255, 255];
    for y in 0..size {
        for x in 0..size {
            // rounded-rect mask (corner radius 7)
            let r = 7.0f32;
            let cx = if x < 7 { (7 - x) as i32 } else if x >= size - 7 { (x - (size - 8)) as i32 } else { 0 };
            let cy = if y < 7 { (7 - y) as i32 } else if y >= size - 7 { (y - (size - 8)) as i32 } else { 0 };
            let corner = cx * cx + cy * cy;
            let inside = if cx > 0 && cy > 0 { corner <= (r * r) as i32 } else { true };
            if !inside {
                continue;
            }
            // white play triangle centred, slightly right of middle
            let tx = (x as f32 - 11.0) / 12.0; // 0 at left edge of triangle
            let ty = (y as f32 - 9.0) / 14.0;
            let in_tri = tx >= 0.0 && (0.0..=1.0).contains(&ty) && tx <= 1.0 - ty;
            let c = if in_tri { white } else { orange };
            let i = ((y * size + x) * 4) as usize;
            rgba[i] = c[0];
            rgba[i + 1] = c[1];
            rgba[i + 2] = c[2];
            rgba[i + 3] = 255;
        }
    }
    (size, size, rgba)
}

/// Spawn the tray + media-key listeners. Actions arrive as `Msg::Tray`.
pub fn spawn(tx: mpsc::Sender<Msg>) {
    spawn_tray(tx.clone());
    spawn_media_keys(tx);
}

fn spawn_tray(tx: mpsc::Sender<Msg>) {
    std::thread::spawn(move || {
        use tray_icon::menu::{Menu, MenuEvent, MenuItem};
        use tray_icon::{Icon, TrayIconBuilder};

        let menu = Menu::new();
        for item in [
            MenuItem::new("▶ / ⏸", true, None),
            MenuItem::new("⏭ Следующий", true, None),
            MenuItem::new("⏮ Предыдущий", true, None),
            MenuItem::new("Выход", true, None),
        ] {
            let _ = menu.append_items(&[&item]);
        }

        let (w, h, rgba) = app_icon_rgba();
        let icon = Icon::from_rgba(rgba, w, h).expect("tray icon");
        let tray = match TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("Mecode SoundCloud")
            .with_icon(icon)
            .build()
        {
            Ok(t) => t,
            Err(e) => {
                eprintln!("tray unavailable: {e}");
                return;
            }
        };

        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            match event.id().0.as_str() {
                "▶ / ⏸" => {
                    let _ = tx.send(Msg::Tray("toggle"));
                }
                "⏭ Следующий" => {
                    let _ = tx.send(Msg::Tray("next"));
                }
                "⏮ Предыдущий" => {
                    let _ = tx.send(Msg::Tray("prev"));
                }
                "Выход" => {
                    let _ = tx.send(Msg::Tray("quit"));
                }
                _ => {}
            }
        }));

        // Keep the tray alive on this thread's stack.
        std::mem::forget(tray);
    });
}

/// Global media keys (play/pause, next, previous) — Windows only.
#[cfg(windows)]
fn spawn_media_keys(tx: mpsc::Sender<Msg>) {
    // VK_MEDIA_PLAY_PAUSE / NEXT / PREV
    const VK_MEDIA_NEXT: u32 = 0xB0;
    const VK_MEDIA_PREV: u32 = 0xB1;
    const VK_MEDIA_PLAY_PAUSE: u32 = 0xB5;

    std::thread::spawn(move || {
        let mut listener = hotkey::Listener::new();
        let register = |listener: &mut hotkey::Listener, vk: u32, tx: mpsc::Sender<Msg>| {
            let _ = listener.register_hotkey(0, vk, move || {
                let action = match vk {
                    VK_MEDIA_PLAY_PAUSE => "toggle",
                    VK_MEDIA_NEXT => "next",
                    _ => "prev",
                };
                let _ = tx.send(Msg::Tray(action));
            });
        };
        register(&mut listener, VK_MEDIA_PLAY_PAUSE, tx.clone());
        register(&mut listener, VK_MEDIA_NEXT, tx.clone());
        register(&mut listener, VK_MEDIA_PREV, tx.clone());
        listener.listen();
    });
}

#[cfg(not(windows))]
fn spawn_media_keys(_tx: mpsc::Sender<Msg>) {}
