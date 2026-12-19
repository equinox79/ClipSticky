//! egui のアプリ本体(描画と操作)

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, FontId, Label, Rect, ResizeDirection,
    ScrollArea, Sense, TextFormat, Stroke, StrokeKind, TextureHandle, TextureOptions, UiBuilder,
    ViewportCommand, pos2, vec2,
};
use eframe::egui::scroll_area::ScrollSource;
use eframe::egui::text::LayoutJob;
use muda::MenuEvent;
use tray_icon::{TrayIcon, TrayIconBuilder};

use crate::clipboard;
use crate::core::content::{Content, ImageContent};
use crate::core::i18n::{self, Language, tr};
use crate::core::convert::{Conversion, conversion_info, convert};
use crate::core::settings::{
    DEFAULT_FONT_SIZE, DEFAULT_SIZE, FONT_SIZE_RANGE, Settings, Theme, View,
};
use crate::core::text::{Piece, code_rows, detail, display_pieces, omitted_note, type_label};
use crate::core::theme::{Palette, blend, palette};
use crate::fonts::{DEFAULT_FONT, FontBook};
use crate::hotkey;
use crate::menu::{AppMenu, Command, tray_icon_rgba};
use crate::platform;
use crate::tr_fmt;

const PAD: f32 = 16.0;
const HEADER_TOP: f32 = 12.0;
const HEADER_H: f32 = 24.0;
const FOOTER_BOTTOM: f32 = 12.0;
const FOOTER_H: f32 = 18.0;
const RADIUS: f32 = 14.0;
const EDGE: f32 = 6.0;
const SMALL: f32 = 12.0;
/// 背景画像の上に重ねるテーマ色の濃さ(0-255)。大きいほど文字が読みやすい
const SCRIM_ALPHA: u32 = 170;
/// 背景画像は読み込み時にこのサイズ(長辺)まで縮小する
const BACKGROUND_MAX_SIDE: u32 = 1280;
/// フォント選択中にウィンドウを広げる最小サイズ
const PICKER_MIN_SIZE: egui::Vec2 = vec2(420.0, 360.0);

struct BackgroundTexture {
    /// (幅px, 高さpx, テーマ, 透明度, 画像の世代)
    key: (usize, usize, Theme, u32, u64),
    tex: TextureHandle,
}

struct FontPicker {
    filter: String,
    /// 開く前の(フォント, サイズ)。キャンセルで戻す
    original: (Option<String>, i32),
    /// 開く前のウィンドウサイズ(広げた場合のみ)
    restore_size: Option<egui::Vec2>,
}

/// 画面の下に出す通知(コピーしました、など)を出しておく時間
const NOTICE_DURATION: Duration = Duration::from_secs(3);

pub struct App {
    settings: Settings,
    content: Content,
    /// 画面の下に出す通知と、出し始めた時刻
    notice: Option<(String, Instant)>,
    clipboard_rx: mpsc::Receiver<Content>,
    monitoring: Arc<AtomicBool>,
    menu: AppMenu,
    command_rx: mpsc::Receiver<Command>,
    tray: Option<TrayIcon>,
    /// 表示 / 非表示のホットキー。登録できなかったときは None
    hotkey: Option<hotkey::Registered>,
    fonts: FontBook,
    prepared: bool,
    scroll_reset: bool,
    image_tex: Option<(u64, TextureHandle)>,
    background: Option<image::RgbaImage>,
    background_gen: u64,
    background_tex: Option<BackgroundTexture>,
    font_picker: Option<FontPicker>,
    /// ウィンドウの位置・サイズが変わってから保存するまでの待ち
    geometry_dirty_since: Option<Instant>,
    /// 移動ドラッグ中の(開始時のウィンドウ位置, 開始時のカーソルの画面座標)
    window_drag: Option<((f32, f32), (f32, f32))>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, mut settings: Settings) -> App {
        // 表示言語(メインスレッドで設定する。メニューや画面の文字列は、これを見て選ぶ)
        i18n::set_lang(i18n::resolve(settings.language));
        let ctx = cc.egui_ctx.clone();
        let mut fonts = FontBook::new();
        ctx.set_fonts(fonts.definitions(settings.font.as_deref()));
        apply_visuals(&ctx, settings.theme);

        let monitoring = Arc::new(AtomicBool::new(true));
        let clipboard_rx = clipboard::spawn(ctx.clone(), monitoring.clone());

        let (tx, command_rx) = mpsc::channel();
        let hotkey = (!settings.hotkey.is_empty())
            .then(|| {
                let (tx, ctx) = (tx.clone(), ctx.clone());
                hotkey::register(&settings.hotkey, move || {
                    let _ = tx.send(Command::ToggleWindow);
                    ctx.request_repaint();
                })
            })
            .flatten();
        let menu = AppMenu::new(&settings, true, hotkey.is_some().then_some(settings.hotkey.as_str()));
        // 他のアプリが使っているなどで登録できなかったら、起動時に知らせる
        let notice = (!settings.hotkey.is_empty() && hotkey.is_none()).then(|| {
            let key = &settings.hotkey;
            (tr_fmt!("ホットキー {key} を使えません", "Hotkey {key} is unavailable"), Instant::now())
        });
        {
            let (tx, ctx) = (tx.clone(), ctx.clone());
            MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
                if let Some(cmd) = Command::from_id(&e.id.0) {
                    let _ = tx.send(cmd);
                    ctx.request_repaint();
                }
            }));
        }

        let (rgba, w, h) = tray_icon_rgba();
        let mut builder = TrayIconBuilder::new()
            .with_menu(Box::new(menu.menu.clone()))
            .with_tooltip("ClipSticky")
            .with_menu_on_left_click(true);
        if let Ok(icon) = tray_icon::Icon::from_rgba(rgba, w, h) {
            builder = builder.with_icon(icon);
        }
        let tray = builder.build().ok();

        let background = settings.background.as_deref().and_then(load_background);
        if background.is_none() {
            settings.background = None; // 読み込めなければ忘れる
        }

        App {
            settings,
            content: Content::Unknown,
            notice,
            clipboard_rx,
            monitoring,
            menu,
            command_rx,
            tray,
            hotkey,
            fonts,
            prepared: false,
            scroll_reset: false,
            image_tex: None,
            background,
            background_gen: 0,
            background_tex: None,
            font_picker: None,
            geometry_dirty_since: None,
            window_drag: None,
        }
    }

    fn is_monitoring(&self) -> bool {
        self.monitoring.load(Ordering::Relaxed)
    }

    fn is_text(&self) -> bool {
        matches!(self.content, Content::Text(_))
    }

    fn sync_menu(&self) {
        self.menu.sync(&self.settings, self.is_monitoring(), self.is_text());
    }

    /// 表示言語を切り替える。メニューの文言は作り直す(トレイのメニューも差し替える)
    fn set_language(&mut self, ctx: &egui::Context, language: Language) {
        self.settings.language = language;
        i18n::set_lang(i18n::resolve(language));
        let key = self.hotkey.is_some().then_some(self.settings.hotkey.as_str());
        self.menu = AppMenu::new(&self.settings, self.is_monitoring(), key);
        if let Some(tray) = &self.tray {
            tray.set_menu(Some(Box::new(self.menu.menu.clone())));
        }
        self.commit(ctx);
    }

    /// 設定を保存し、メニューと画面に反映する
    fn commit(&mut self, ctx: &egui::Context) {
        self.sync_menu();
        self.settings.save();
        ctx.request_repaint();
    }

    /// クリップボードの新しい内容に差し替える
    fn set_content(&mut self, content: Content) {
        self.content = content;
        self.scroll_reset = true;
        self.sync_menu();
    }

    /// 画面の下に、しばらく通知を出す
    fn notify(&mut self, ctx: &egui::Context, message: impl Into<String>) {
        self.notice = Some((message.into(), Instant::now()));
        ctx.request_repaint_after(NOTICE_DURATION + Duration::from_millis(100));
    }

    /// テキストをクリップボードに入れる。入れると、監視スレッドが読み直して、画面の内容も入れ替わる
    fn copy_text(&mut self, ctx: &egui::Context, text: String, done: &str) {
        let result = arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text));
        match result {
            Ok(()) => self.notify(ctx, done),
            Err(e) => self.notify(ctx, tr_fmt!("コピーできませんでした: {e}", "Could not copy: {e}")),
        }
    }

    /// テキストを変換して、クリップボードに入れ直す
    fn convert_and_copy(&mut self, ctx: &egui::Context, conversion: Conversion) {
        let Content::Text(text) = &self.content else {
            self.notify(ctx, tr("テキストのときだけ変換できます", "Only text can be converted"));
            return;
        };
        let converted = convert(text, conversion);
        if converted == *text {
            self.notify(ctx, tr("変化はありませんでした", "No change"));
            return;
        }
        let label = conversion_info(conversion).label();
        let done = tr_fmt!("「{label}」を実行して、クリップボードに入れました", "Copied: {label}");
        self.copy_text(ctx, converted, &done);
    }

    fn apply_font(&mut self, ctx: &egui::Context) {
        ctx.set_fonts(self.fonts.definitions(self.settings.font.as_deref()));
    }

    fn set_background(&mut self, ctx: &egui::Context, path: Option<String>) {
        match path {
            Some(p) => match load_background(&p) {
                Some(img) => {
                    self.background = Some(img);
                    self.settings.background = Some(p);
                }
                None => {
                    rfd::MessageDialog::new()
                        .set_title("ClipSticky")
                        .set_description(tr(
                            "画像を読み込めませんでした。\n対応形式: PNG / JPEG / BMP / GIF / WebP",
                            "Could not load the image.\nSupported formats: PNG / JPEG / BMP / GIF / WebP",
                        ))
                        .set_level(rfd::MessageLevel::Warning)
                        .show();
                    return;
                }
            },
            None => {
                self.background = None;
                self.settings.background = None;
            }
        }
        self.background_gen += 1;
        self.background_tex = None;
        self.commit(ctx);
    }

    fn run(&mut self, cmd: Command, ctx: &egui::Context, frame: &eframe::Frame) {
        match cmd {
            Command::ToggleWindow if platform::is_visible() => platform::hide(),
            Command::ToggleWindow => platform::show(),
            Command::ToggleMonitoring => {
                let now = !self.is_monitoring();
                self.monitoring.store(now, Ordering::Relaxed);
                self.commit(ctx);
            }
            Command::View(v) => {
                self.settings.view = v;
                self.scroll_reset = true;
                self.commit(ctx);
            }
            Command::Convert(conversion) => self.convert_and_copy(ctx, conversion),
            Command::Language(language) => self.set_language(ctx, language),
            Command::Theme(t) => {
                self.settings.theme = t;
                apply_visuals(ctx, t);
                self.commit(ctx);
            }
            Command::Opacity(o) => {
                self.settings.opacity = o;
                self.commit(ctx);
            }
            Command::BackgroundSelect => {
                let picked = rfd::FileDialog::new()
                    .set_parent(frame)
                    .add_filter(tr("画像ファイル", "Image files"), &["png", "jpg", "jpeg", "bmp", "gif", "webp"])
                    .pick_file();
                if let Some(path) = picked {
                    self.set_background(ctx, Some(path.display().to_string()));
                }
            }
            Command::BackgroundClear => self.set_background(ctx, None),
            Command::FontSelect => {
                platform::show();
                let size = ctx.input(|i| i.viewport().inner_rect).map(|r| r.size());
                let restore_size = size.filter(|s| s.x < PICKER_MIN_SIZE.x || s.y < PICKER_MIN_SIZE.y);
                if let Some(s) = size {
                    let target = vec2(s.x.max(PICKER_MIN_SIZE.x), s.y.max(PICKER_MIN_SIZE.y));
                    if restore_size.is_some() {
                        ctx.send_viewport_cmd(ViewportCommand::InnerSize(target));
                    }
                }
                self.font_picker = Some(FontPicker {
                    filter: String::new(),
                    original: (self.settings.font.clone(), self.settings.font_size),
                    restore_size,
                });
                ctx.request_repaint();
            }
            Command::FontReset => {
                self.settings.font = None;
                self.settings.font_size = DEFAULT_FONT_SIZE;
                self.apply_font(ctx);
                self.commit(ctx);
            }
            Command::Exit => {
                self.settings.save();
                self.tray = None; // トレイのアイコンを消してから終了する
                std::process::exit(0);
            }
        }
    }

    /// 初回のウィンドウ設定と、保存位置がないときの初期位置
    fn first_frame(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        platform::prepare_window(frame);
        platform::restore_position(self.settings.pos_px);
        if self.settings.pos.is_none()
            && self.settings.pos_px.is_none()
            && let Some(monitor) = ctx.input(|i| i.viewport().monitor_size)
        {
            let size = self.settings.size.unwrap_or(DEFAULT_SIZE);
            ctx.send_viewport_cmd(ViewportCommand::OuterPosition(pos2(monitor.x - size.0 - 24.0, 24.0)));
        }
    }

    /// ウィンドウの位置・サイズを記録し、落ち着いたら保存する
    fn track_geometry(&mut self, ctx: &egui::Context) {
        let (outer, inner) = ctx.input(|i| (i.viewport().outer_rect, i.viewport().inner_rect));
        if let (Some(outer), Some(inner)) = (outer, inner) {
            let pos = Some((outer.min.x, outer.min.y));
            let size = Some((inner.width(), inner.height()));
            let pos_px = platform::window_px();
            // フォント選択中に一時的に広げたサイズは保存しない
            let picking = self.font_picker.is_some();
            if pos != self.settings.pos || pos_px != self.settings.pos_px || (!picking && size != self.settings.size) {
                self.settings.pos = pos;
                self.settings.pos_px = pos_px;
                if !picking {
                    self.settings.size = size;
                }
                self.geometry_dirty_since = Some(Instant::now());
            }
        }
        if let Some(since) = self.geometry_dirty_since {
            let idle = !ctx.input(|i| i.pointer.any_down());
            if idle && since.elapsed() > Duration::from_millis(500) {
                self.settings.save();
                self.geometry_dirty_since = None;
            } else {
                ctx.request_repaint_after(Duration::from_millis(250));
            }
        }
    }

    fn image_texture(cache: &mut Option<(u64, TextureHandle)>, ctx: &egui::Context, img: &ImageContent) -> TextureHandle {
        if let Some((id, tex)) = &*cache
            && *id == img.id
        {
            return tex.clone();
        }
        let max = ctx.input(|i| i.max_texture_side);
        let color = if img.width.max(img.height) > max {
            let src = image::RgbaImage::from_raw(img.width as u32, img.height as u32, img.rgba.clone());
            match src {
                Some(src) => {
                    let small = image::imageops::thumbnail(&src, max as u32, max as u32);
                    egui::ColorImage::from_rgba_unmultiplied(
                        [small.width() as usize, small.height() as usize],
                        small.as_raw(),
                    )
                }
                None => egui::ColorImage::example(),
            }
        } else {
            egui::ColorImage::from_rgba_unmultiplied([img.width, img.height], &img.rgba)
        };
        let tex = ctx.load_texture("clipboard-image", color, TextureOptions::LINEAR);
        *cache = Some((img.id, tex.clone()));
        tex
    }

    // ---------- 描画 ----------

    fn paint_card(&mut self, ui: &egui::Ui, rect: Rect, pal: &Palette) {
        let ppp = ui.ctx().pixels_per_point();
        let alpha = (self.settings.opacity * 255 / 100) as u8;
        let radius = CornerRadius::same(RADIUS as u8);
        let painter = ui.painter();

        if let Some(bg) = &self.background {
            let size = ((rect.width() * ppp).round() as usize, (rect.height() * ppp).round() as usize);
            let key = (size.0, size.1, self.settings.theme, self.settings.opacity, self.background_gen);
            let dragging = ui.ctx().input(|i| i.pointer.any_down());
            let stale = match &self.background_tex {
                None => true,
                // サイズ変更中は作り直さず、いまの画像を引き伸ばして使う(重いため)
                Some(t) => t.key != key && !(dragging && t.key.2 == key.2 && t.key.3 == key.3 && t.key.4 == key.4),
            };
            if stale {
                let img = bake_background(bg, size, RADIUS * ppp, pal, alpha);
                let tex = ui.ctx().load_texture("background", img, TextureOptions::LINEAR);
                self.background_tex = Some(BackgroundTexture { key, tex });
            }
            if let Some(t) = &self.background_tex {
                let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                painter.image(t.tex.id(), rect, uv, Color32::WHITE);
            }
        } else {
            let c = pal.bg;
            painter.rect_filled(rect, radius, Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), alpha));
        }
        let b = pal.border;
        painter.rect_stroke(
            rect,
            radius,
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(b.r(), b.g(), b.b(), alpha.max(160))),
            StrokeKind::Inside,
        );
    }

    /// ウィンドウ端のリサイズ。端の上にいれば方向を返す
    fn resize_zone(pos: egui::Pos2, rect: Rect) -> Option<ResizeDirection> {
        let near_left = pos.x <= rect.left() + EDGE;
        let near_right = pos.x >= rect.right() - EDGE;
        let near_top = pos.y <= rect.top() + EDGE;
        let near_bottom = pos.y >= rect.bottom() - EDGE;
        // 右下は、つまみ(角)を広めに取る
        let grip = pos.x >= rect.right() - 14.0 && pos.y >= rect.bottom() - 14.0;
        use ResizeDirection::*;
        match (near_left, near_right || grip && near_right, near_top, near_bottom || grip) {
            _ if grip => Some(SouthEast),
            (true, _, true, _) => Some(NorthWest),
            (_, true, true, _) => Some(NorthEast),
            (true, _, _, true) => Some(SouthWest),
            (_, true, _, true) => Some(SouthEast),
            (true, ..) => Some(West),
            (_, true, ..) => Some(East),
            (_, _, true, _) => Some(North),
            (_, _, _, true) => Some(South),
            _ => None,
        }
    }

    fn cursor_for(dir: ResizeDirection) -> CursorIcon {
        use ResizeDirection::*;
        match dir {
            North | South => CursorIcon::ResizeVertical,
            East | West => CursorIcon::ResizeHorizontal,
            NorthWest | SouthEast => CursorIcon::ResizeNwSe,
            NorthEast | SouthWest => CursorIcon::ResizeNeSw,
        }
    }

    fn ui_content(&mut self, ui: &mut egui::Ui, area: Rect, pal: &Palette) {
        let px = self.settings.font_size as f32;
        let body = FontId::proportional(px);
        let reset = std::mem::take(&mut self.scroll_reset);
        let text_color = pal.text;

        let scroll = |reset: bool| {
            let mut s = ScrollArea::vertical()
                .id_salt("content")
                .auto_shrink([false, false])
                .scroll_source(ScrollSource::MOUSE_WHEEL | ScrollSource::SCROLL_BAR);
            if reset {
                s = s.vertical_scroll_offset(0.0);
            }
            s
        };

        match &self.content {
            Content::Image(img) => {
                let tex = Self::image_texture(&mut self.image_tex, ui.ctx(), img);
                let (iw, ih) = (img.width as f32, img.height as f32);
                let scale = (area.width() / iw).min(area.height() / ih);
                let rect = Rect::from_min_size(area.min, vec2(iw * scale, ih * scale));
                let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                ui.painter().image(tex.id(), rect, uv, Color32::WHITE);
            }
            Content::Text(t) if self.settings.view == View::Codes => {
                let (rows, omitted) = code_rows(t);
                let row_h = px + 7.0;
                let k = px / DEFAULT_FONT_SIZE as f32;
                let cols = [0.0, 76.0 * k, 160.0 * k, 268.0 * k];
                let total = rows.len() + usize::from(omitted > 0);
                scroll(reset).show_rows(ui, row_h, total, |ui, range| {
                    for i in range {
                        let (rect, _) = ui.allocate_exact_size(vec2(area.width(), row_h), Sense::hover());
                        let painter = ui.painter();
                        if let Some(row) = rows.get(i) {
                            let cells = [&row.shown, &row.code, &row.utf8, &row.name];
                            for (k, cell) in cells.iter().enumerate() {
                                let color = if k < 2 { text_color } else { pal.muted };
                                // バックスラッシュだけは等幅フォントで描く(append_text の説明を参照)
                                let font = if cell.as_str() == "\\" { FontId::monospace(px) } else { body.clone() };
                                painter.text(
                                    pos2(rect.left() + cols[k], rect.center().y),
                                    Align2::LEFT_CENTER,
                                    cell,
                                    font,
                                    color,
                                );
                            }
                        } else {
                            painter.text(
                                rect.left_center(),
                                Align2::LEFT_CENTER,
                                omitted_note(omitted).trim_start().to_string(),
                                body.clone(),
                                pal.muted,
                            );
                        }
                    }
                });
            }
            Content::Text(_) | Content::Files(_) | Content::Error(_) | Content::Unknown => {
                // (文字列, 記号か) の片に分けて、記号だけを薄い色で描く(エディタの制御文字表示と同じ)
                let pieces = match &self.content {
                    Content::Text(t) => display_pieces(t, self.settings.view),
                    Content::Files(f) => vec![Piece { text: f.join("\n"), marker: false }],
                    Content::Error(e) => {
                        vec![Piece { text: tr_fmt!("取得エラー: {}", "Error: {}", e.message()), marker: false }]
                    }
                    _ => vec![Piece {
                        text: tr("未知の形式(または空)です。", "Unknown format (or empty).").to_string(),
                        marker: true,
                    }],
                };
                let mut job = LayoutJob::default();
                job.wrap.max_width = area.width();
                for piece in &pieces {
                    let color = if piece.marker { pal.muted } else { text_color };
                    append_text(&mut job, &piece.text, px, color);
                }
                scroll(reset).show(ui, |ui| {
                    ui.set_width(area.width());
                    ui.add(Label::new(job).wrap().selectable(false));
                });
            }
        }
    }

    fn ui_font_picker(&mut self, ui: &mut egui::Ui, area: Rect, pal: &Palette) {
        #[derive(PartialEq)]
        enum Action {
            None,
            Choose(String),
            Ok,
            Cancel,
        }
        let mut action = Action::None;
        let mut size = self.settings.font_size;
        let current = self.settings.font.clone().unwrap_or_else(|| DEFAULT_FONT.to_string());
        let mut picker = self.font_picker.take().expect("font picker is open");

        // 一覧は、背景の透明度や背景画像に関係なく読めるように、不透明な面の上に、テーマの色で描く
        let panel = area.expand(6.0);
        ui.painter().rect_filled(panel, 8.0, pal.bg);
        ui.painter().rect_stroke(panel, 8.0, Stroke::new(1.0, pal.border), egui::StrokeKind::Inside);
        let field = pal.bg.lerp_to_gamma(pal.text, 0.08);
        {
            let v = ui.visuals_mut();
            v.override_text_color = Some(pal.text);
            v.extreme_bg_color = field;
            v.widgets.inactive.weak_bg_fill = field;
            v.widgets.inactive.bg_fill = field;
            v.widgets.hovered.weak_bg_fill = pal.border;
            v.widgets.active.weak_bg_fill = pal.border;
            v.selection.bg_fill = pal.border;
            v.selection.stroke = Stroke::new(1.0, pal.text);
        }

        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                ui.label(tr("絞り込み", "Filter"));
                ui.add(egui::TextEdit::singleline(&mut picker.filter).desired_width(150.0));
                ui.label(tr("サイズ", "Size"));
                ui.add(
                    egui::DragValue::new(&mut size)
                        .range(FONT_SIZE_RANGE.0..=FONT_SIZE_RANGE.1)
                        .suffix(" px"),
                );
            });
            let filter = picker.filter.to_lowercase();
            let names: Vec<&String> = self
                .fonts
                .families
                .iter()
                .filter(|n| filter.is_empty() || n.to_lowercase().contains(&filter))
                .collect();
            let list_h = (area.height() - 70.0).max(60.0);
            ScrollArea::vertical()
                .id_salt("fonts")
                .max_height(list_h)
                .auto_shrink([false, false])
                .show_rows(ui, 22.0, names.len(), |ui, range| {
                    for i in range {
                        let name = names[i];
                        if ui.selectable_label(*name == current, name.as_str()).clicked() {
                            action = Action::Choose(name.clone());
                        }
                    }
                });
            ui.horizontal(|ui| {
                if ui.button("OK").clicked() {
                    action = Action::Ok;
                }
                if ui.button(tr("キャンセル", "Cancel")).clicked() {
                    action = Action::Cancel;
                }
            });
        });

        let ctx = ui.ctx().clone();
        if size != self.settings.font_size {
            self.settings.font_size = size;
        }
        match action {
            Action::Choose(name) => {
                self.settings.font = Some(name);
                self.apply_font(&ctx);
                self.font_picker = Some(picker);
            }
            Action::None => self.font_picker = Some(picker),
            Action::Ok => {
                if let Some(s) = picker.restore_size {
                    ctx.send_viewport_cmd(ViewportCommand::InnerSize(s));
                }
                self.commit(&ctx);
            }
            Action::Cancel => {
                (self.settings.font, self.settings.font_size) = picker.original.clone();
                self.apply_font(&ctx);
                if let Some(s) = picker.restore_size {
                    ctx.send_viewport_cmd(ViewportCommand::InnerSize(s));
                }
                self.commit(&ctx);
            }
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        while let Ok(content) = self.clipboard_rx.try_recv() {
            self.set_content(content);
            platform::show();
        }
        while let Ok(cmd) = self.command_rx.try_recv() {
            self.run(cmd, ctx, frame);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if !self.prepared {
            self.prepared = true;
            self.first_frame(&ctx, frame);
        }
        platform::ensure_style();
        platform::clip_to_client();
        self.track_geometry(&ctx);

        let pal = palette(self.settings.theme);
        let full = ui.max_rect();
        self.paint_card(ui, full, &pal);

        // ウィンドウ全体: ドラッグで移動、右クリックでメニュー、端でリサイズ
        let whole = ui.interact(full, egui::Id::new("window"), Sense::click());
        let pointer = ctx.input(|i| i.pointer.hover_pos());
        let zone = pointer.and_then(|p| Self::resize_zone(p, full));
        if let Some(dir) = zone {
            ctx.set_cursor_icon(Self::cursor_for(dir));
            if ctx.input(|i| i.pointer.primary_pressed()) {
                ctx.send_viewport_cmd(ViewportCommand::BeginResize(dir));
            }
        }
        // 移動: ウィジェット(スクロールバーなど)をドラッグしていなければ、どこをドラッグしても動かせる。
        // 子ウィジェットが先にポインタを取ることがあるため、レスポンスではなく生の入力で判定する。
        // 移動は、カーソルの画面座標の差でウィンドウ位置を更新する(winit のドラッグ開始は、この種の窓では効かない)
        let (dragging, down, origin) = ctx.input(|i| {
            (i.pointer.is_decidedly_dragging(), i.pointer.primary_down(), i.pointer.press_origin())
        });
        if !down {
            self.window_drag = None;
        } else if self.window_drag.is_none()
            && dragging
            && ctx.dragged_id().is_none()
            && origin.is_some_and(|o| Self::resize_zone(o, full).is_none())
        {
            let outer = ctx.input(|i| i.viewport().outer_rect);
            let hover = ctx.input(|i| i.pointer.hover_pos());
            let start = outer.and_then(platform::drag_origin);
            if let (Some(start), Some(cursor), Some(hover), Some(origin)) = (start, platform::cursor_pos(ctx.pixels_per_point()), hover, origin) {
                // 判定が遅れる分(押してからの移動量)を引いて、押した位置のカーソル座標を基準にする
                let moved = (hover - origin) * platform::units_per_point(ctx.pixels_per_point());
                self.window_drag = Some((start, (cursor.0 - moved.x, cursor.1 - moved.y)));
            }
        }
        if let (Some((start_pos, start_cursor)), Some(cursor)) = (self.window_drag, platform::cursor_pos(ctx.pixels_per_point())) {
            let pos = (start_pos.0 + cursor.0 - start_cursor.0, start_pos.1 + cursor.1 - start_cursor.1);
            platform::move_window(&ctx, pos);
        }
        if whole.secondary_clicked() {
            platform::show_context_menu(frame, &self.menu.menu);
        }

        // ヘッダー: アプリ名・種類・閉じるボタン
        let header = Rect::from_min_size(
            full.min + vec2(PAD, HEADER_TOP),
            vec2(full.width() - PAD * 2.0 - 28.0, HEADER_H),
        );
        let painter = ui.painter();
        let small = FontId::proportional(SMALL);
        let name_color = blend(pal.muted, pal.bg, 55);
        let name_rect = painter.text(header.left_center(), Align2::LEFT_CENTER, "ClipSticky", small.clone(), name_color);
        let label = if self.font_picker.is_some() {
            tr("フォント", "Font")
        } else {
            match (&self.content, self.settings.view) {
                (Content::Text(_), View::Controls) => tr("テキスト · 制御文字", "Text · control characters"),
                (Content::Text(_), View::Codes) => tr("テキスト · 文字コード", "Text · character codes"),
                (c, _) => type_label(c),
            }
        };
        painter.with_clip_rect(header).text(
            pos2(name_rect.right() + 10.0, header.center().y),
            Align2::LEFT_CENTER,
            label,
            small.clone(),
            pal.muted,
        );

        let close = Rect::from_center_size(pos2(full.right() - 12.0 - 14.0, full.top() + 10.0 + 14.0), vec2(28.0, 28.0));
        let close_resp = ui.interact(close, egui::Id::new("close"), Sense::click());
        let close_color = if close_resp.hovered() { pal.text } else { pal.muted };
        ui.painter().text(close.center(), Align2::CENTER_CENTER, "×", FontId::proportional(22.0), close_color);
        if close_resp.hovered() {
            ctx.set_cursor_icon(CursorIcon::PointingHand);
        }
        if close_resp.clicked() {
            platform::hide();
        }

        // フッター: 状態インジケーターと詳細・リサイズつまみ
        let footer = Rect::from_min_max(
            pos2(full.left() + PAD, full.bottom() - FOOTER_BOTTOM - FOOTER_H),
            pos2(full.right() - PAD - 14.0, full.bottom() - FOOTER_BOTTOM),
        );
        let monitoring = self.is_monitoring();
        let dot = if monitoring { Color32::from_rgb(0x34, 0xC7, 0x59) } else { Color32::from_rgb(0xFF, 0x9F, 0x0A) };
        let painter = ui.painter();
        painter.circle_filled(pos2(footer.left() + 4.0, footer.center().y), 4.0, dot);
        let status = if monitoring { tr("監視中", "Monitoring") } else { tr("一時停止中", "Paused") };
        // 通知があるうちは、状態の代わりに通知を出す
        let notice = self.notice.as_ref().filter(|(_, since)| since.elapsed() < NOTICE_DURATION).map(|(m, _)| m.clone());
        let (info, info_color) = match notice {
            Some(message) => (message, pal.text),
            None => (
                match detail(&self.content) {
                    d if d.is_empty() => status.to_string(),
                    d => format!("{status}  ·  {d}"),
                },
                pal.muted,
            ),
        };
        painter.with_clip_rect(footer).text(
            pos2(footer.left() + 16.0, footer.center().y),
            Align2::LEFT_CENTER,
            info,
            small,
            info_color,
        );
        for k in 1..=3 {
            let d = 4.0 * k as f32;
            let (x, y) = (full.right() - 6.0, full.bottom() - 6.0);
            painter.line_segment([pos2(x, y - d), pos2(x - d, y)], Stroke::new(1.0, pal.muted));
        }

        // コンテンツ
        let area = Rect::from_min_max(
            pos2(full.left() + PAD, header.bottom() + 8.0),
            pos2(full.right() - PAD, footer.top() - 8.0),
        );
        if area.width() > 10.0 && area.height() > 10.0 {
            ui.scope_builder(UiBuilder::new().max_rect(area), |ui| {
                ui.set_clip_rect(area.intersect(ui.clip_rect()));
                if self.font_picker.is_some() {
                    self.ui_font_picker(ui, area, &pal);
                } else {
                    self.ui_content(ui, area, &pal);
                }
            });
        }
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.settings.save();
    }
}

/// `job` に文字列を足す。日本語フォントはバックスラッシュ(U+005C)を円記号(¥)の字形で描くため、
/// コマンドやパスを正しく読めるよう、`\` だけを等幅フォントで描く
fn append_text(job: &mut LayoutJob, text: &str, size: f32, color: Color32) {
    let proportional = FontId::proportional(size);
    let mut rest = text;
    while let Some(i) = rest.find('\\') {
        if i > 0 {
            job.append(&rest[..i], 0.0, TextFormat::simple(proportional.clone(), color));
        }
        job.append("\\", 0.0, TextFormat::simple(FontId::monospace(size), color));
        rest = &rest[i + 1..];
    }
    if !rest.is_empty() {
        job.append(rest, 0.0, TextFormat::simple(proportional, color));
    }
}

fn apply_visuals(ctx: &egui::Context, theme: Theme) {
    let mut v = if theme == Theme::Dark { egui::Visuals::dark() } else { egui::Visuals::light() };
    v.panel_fill = Color32::TRANSPARENT;
    v.window_fill = Color32::TRANSPARENT;
    ctx.set_visuals(v);
}

fn load_background(path: &str) -> Option<image::RgbaImage> {
    let mut img = image::open(path).ok()?;
    if img.width().max(img.height()) > BACKGROUND_MAX_SIDE {
        img = img.thumbnail(BACKGROUND_MAX_SIDE, BACKGROUND_MAX_SIDE);
    }
    let mut rgba = img.to_rgba8();
    // 透過部分は白と合成する
    for px in rgba.pixels_mut() {
        let a = px[3] as u32;
        for c in &mut px.0[..3] {
            *c = ((*c as u32 * a + 255 * (255 - a)) / 255) as u8;
        }
        px[3] = 255;
    }
    Some(rgba)
}

/// 背景画像を cover(縦横比を保ち、はみ出た分は中央でトリミング)で `size` に合わせ、
/// テーマ色を重ね、角丸の外側を透明にしたテクスチャ用の画像を作る
fn bake_background(src: &image::RgbaImage, size: (usize, usize), radius: f32, pal: &Palette, alpha: u8) -> egui::ColorImage {
    let (w, h) = (size.0.max(1), size.1.max(1));
    let (iw, ih) = src.dimensions();
    let scale = (w as f32 / iw as f32).max(h as f32 / ih as f32);
    let cw = ((w as f32 / scale).round() as u32).clamp(1, iw);
    let ch = ((h as f32 / scale).round() as u32).clamp(1, ih);
    let cropped = image::imageops::crop_imm(src, (iw - cw) / 2, (ih - ch) / 2, cw, ch).to_image();
    let resized = image::imageops::resize(&cropped, w as u32, h as u32, image::imageops::FilterType::Triangle);

    let (br, bg, bb) = (pal.bg.r() as u32, pal.bg.g() as u32, pal.bg.b() as u32);
    let mix = |c: u8, b: u32| ((c as u32 * (255 - SCRIM_ALPHA) + b * SCRIM_ALPHA) / 255) as u8;
    let (cx, cy) = (w as f32 / 2.0, h as f32 / 2.0);
    let mut out = Vec::with_capacity(w * h * 4);
    for (x, y, px) in resized.enumerate_pixels() {
        // 角丸の距離場でアンチエイリアスしたカバレッジを求める
        let dx = ((x as f32 + 0.5 - cx).abs() - (cx - radius)).max(0.0);
        let dy = ((y as f32 + 0.5 - cy).abs() - (cy - radius)).max(0.0);
        let coverage = (0.5 - ((dx * dx + dy * dy).sqrt() - radius)).clamp(0.0, 1.0);
        out.extend_from_slice(&[mix(px[0], br), mix(px[1], bg), mix(px[2], bb), (alpha as f32 * coverage) as u8]);
    }
    egui::ColorImage::from_rgba_unmultiplied([w, h], &out)
}
