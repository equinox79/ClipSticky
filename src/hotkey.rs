//! 付箋の表示 / 非表示を切り替えるグローバルホットキー(global-hotkey)。どのアプリを使っていても効く

use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};

/// 登録したホットキー。破棄すると登録が解除されるので、アプリが持ち続ける
pub struct Registered {
    _manager: GlobalHotKeyManager,
}

/// `spec`(`Ctrl+Alt+V` のような書式)を登録し、押されるたびに `on_press` を呼ぶ。
/// イベントループのあるメインスレッドから呼ぶこと。
/// 書式の誤りや、他のアプリが使用中のときは失敗する
pub fn register(spec: &str, on_press: impl Fn() + Send + Sync + 'static) -> Option<Registered> {
    let hotkey: HotKey = spec.parse().ok()?;
    let manager = GlobalHotKeyManager::new().ok()?;
    manager.register(hotkey).ok()?;
    GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
        if e.state == HotKeyState::Pressed {
            on_press();
        }
    }));
    Some(Registered { _manager: manager })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_hotkey_is_parsable() {
        assert!(crate::core::settings::DEFAULT_HOTKEY.parse::<HotKey>().is_ok());
    }
}
