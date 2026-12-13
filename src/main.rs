#![allow(
    // No need for harsh threshold here.
    clippy::too_many_arguments,
    // More regular structure is fine.
    clippy::collapsible_if,
)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use blade_egui as be;
use blade_graphics as bg;
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet, VecDeque},
    fs,
    hash::{Hash, Hasher},
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

mod image_decode;
mod input;
mod replay_runner;
mod snapshot_render;
mod ui;

use fileman::{app_state, core, theme, workers};
mod replay;

const ROW_HEIGHT: f32 = 24.0;
const SIZE_COL_WIDTH: f32 = 84.0;
const DATE_COL_WIDTH: f32 = 110.0;
const SNAPSHOT_WIDTH: u32 = 800;
const SNAPSHOT_HEIGHT: u32 = 600;
const MAX_IMAGE_TEXTURES: usize = 64;
const MAX_IMAGE_UPLOADS_PER_FRAME: usize = 2;
const MAX_TEXTURE_SIDE: u32 = 1024;

struct UiCache {
    left_rows: usize,
    right_rows: usize,
    scroll_mode: ScrollMode,
    last_left_selected: usize,
    last_right_selected: usize,
    last_active_panel: core::ActivePanel,
    last_left_dir_token: u64,
    last_right_dir_token: u64,
    /// Selection index before `handle_keyboard` this frame. Keyboard moves
    /// the cursor before scroll mode is decided; mouse clicks do it after.
    pre_keyboard_left: usize,
    pre_keyboard_right: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScrollMode {
    Default,
    ForceActive,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ContainerLoadMode {
    UseCache,
    ForceReload,
}

/// A channel sender that automatically wakes the UI event loop on every send.
struct WakeSender<T> {
    tx: mpsc::Sender<T>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl<T> WakeSender<T> {
    fn send(&self, value: T) -> Result<(), mpsc::SendError<T>> {
        let result = self.tx.send(value);
        (self.wake)();
        result
    }
}

impl<T> Clone for WakeSender<T> {
    fn clone(&self) -> Self {
        WakeSender {
            tx: self.tx.clone(),
            wake: self.wake.clone(),
        }
    }
}

fn wake_channel<T>(
    proxy: &winit::event_loop::EventLoopProxy<UserEvent>,
) -> (WakeSender<T>, mpsc::Receiver<T>) {
    let (tx, rx) = mpsc::channel();
    let proxy = proxy.clone();
    let wake = Arc::new(move || {
        let _ = proxy.send_event(UserEvent::Wake);
    }) as Arc<dyn Fn() + Send + Sync>;
    (WakeSender { tx, wake }, rx)
}

impl UiCache {
    fn snapshot_selection(&mut self, app: &app_state::AppState) {
        self.pre_keyboard_left = app.left_panel.browser().selected_index;
        self.pre_keyboard_right = app.right_panel.browser().selected_index;
    }

    fn update_scroll_mode(&mut self, app: &app_state::AppState) {
        let left_selected = app.left_panel.browser().selected_index;
        let right_selected = app.right_panel.browser().selected_index;
        let active = app.active_panel;
        let left_dir = app.left_panel.browser().dir_token;
        let right_dir = app.right_panel.browser().dir_token;
        let dir_changed =
            left_dir != self.last_left_dir_token || right_dir != self.last_right_dir_token;
        // Keyboard moves the cursor before this runs; a mouse click does it
        // during draw. Recentering after a click pulls the row out from under
        // the pointer, so a double-click opens a different file (#89).
        let keyboard_moved =
            left_selected != self.pre_keyboard_left || right_selected != self.pre_keyboard_right;
        self.scroll_mode = if dir_changed || keyboard_moved {
            ScrollMode::ForceActive
        } else {
            ScrollMode::Default
        };
        self.last_left_selected = left_selected;
        self.last_right_selected = right_selected;
        self.last_active_panel = active;
        self.last_left_dir_token = left_dir;
        self.last_right_dir_token = right_dir;
    }
}

struct ImageRequest {
    key: String,
    source: ImageSource,
}

struct ImageResult {
    key: String,
    image: image_decode::DecodedImage,
    meta: image_decode::ImageMeta,
    /// When true, a higher-quality version is still being decoded.
    refining: bool,
}

enum ImageResponse {
    Ok(ImageResult),
    Err { key: String, message: String },
}

enum ImageSource {
    Fs(PathBuf),
    Container {
        kind: core::ContainerKind,
        archive_path: PathBuf,
        inner_path: String,
    },
    Remote {
        host: String,
        path: String,
    },
}

/// Cache key for a previewed image. The backing file's last-modified time is
/// folded in — the image file itself for a filesystem preview, the archive
/// file for a container preview — so editing either in place produces a fresh
/// key and the stale decoded texture is bypassed instead of shown. Remote
/// images key on their location only. Both the draw path (ui::preview) and the
/// redraw-throttle check must derive the key here so they stay in lockstep.
pub(crate) fn image_cache_key(loc: &core::ImageLocation) -> String {
    // Append `path`'s last-modified time to `base` so a fresh edit misses the
    // cache. Leaves `base` untouched if the mtime can't be read.
    fn stamp(path: &std::path::Path, base: String) -> String {
        match std::fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        {
            Some(d) => format!("{base}\0{}", d.as_nanos()),
            None => base,
        }
    }
    match loc {
        core::ImageLocation::Fs(path) => stamp(path, path.to_string_lossy().into_owned()),
        core::ImageLocation::Container {
            kind,
            archive_path,
            inner_path,
        } => {
            let base = format!(
                "{}::{}:/{}",
                archive_path.to_string_lossy(),
                match kind {
                    core::ContainerKind::Zip => "zip",
                    core::ContainerKind::Tar => "tar",
                    core::ContainerKind::TarGz => "tar.gz",
                    core::ContainerKind::TarBz2 => "tar.bz2",
                },
                inner_path
            );
            stamp(archive_path, base)
        }
        core::ImageLocation::Remote { host, path } => format!("sftp://{host}{path}"),
    }
}

struct HighlightRequest {
    key: String,
    text: String,
    ext: Option<String>,
    theme_kind: theme::ThemeKind,
}

struct HighlightResult {
    key: String,
    job: egui::text::LayoutJob,
}

struct AnimationData {
    frames: Vec<egui::ColorImage>,
    delays: Vec<u32>,
    total_duration_ms: u64,
}

#[derive(Default)]
struct ImageCache {
    textures: HashMap<String, egui::TextureHandle>,
    animations: HashMap<String, AnimationData>,
    meta: HashMap<String, image_decode::ImageMeta>,
    failures: HashMap<String, String>,
    pending: HashSet<String>,
    /// Keys where a fast preview is shown but full decode is still in progress,
    /// mapped to when the current tier was first displayed.
    refining: HashMap<String, std::time::Instant>,
    order: VecDeque<String>,
}

/// Minimum time a progressive preview tier is shown before being replaced.
const MIN_REFINING_DISPLAY: std::time::Duration = std::time::Duration::from_millis(150);

fn touch_image(cache: &mut ImageCache, key: &str) {
    if let Some(pos) = cache.order.iter().position(|p| p == key) {
        cache.order.remove(pos);
        cache.order.push_back(key.to_string());
    }
}

fn color32(c: theme::Color) -> egui::Color32 {
    egui::Color32::from_rgba_unmultiplied(
        (c.r.clamp(0.0, 1.0) * 255.0) as u8,
        (c.g.clamp(0.0, 1.0) * 255.0) as u8,
        (c.b.clamp(0.0, 1.0) * 255.0) as u8,
        (c.a.clamp(0.0, 1.0) * 255.0) as u8,
    )
}

fn blend_color(base: theme::Color, tint: theme::Color, t: f32) -> theme::Color {
    let t = t.clamp(0.0, 1.0);
    theme::Color::rgba(
        base.r + (tint.r - base.r) * t,
        base.g + (tint.g - base.g) * t,
        base.b + (tint.b - base.b) * t,
        base.a,
    )
}

fn fade_color(color: theme::Color, factor: f32) -> theme::Color {
    theme::Color::rgba(
        color.r,
        color.g,
        color.b,
        (color.a * factor).clamp(0.0, 1.0),
    )
}

fn cursor_row_col(text: &str, cursor: usize) -> (usize, usize) {
    let mut row = 1usize;
    let mut col = 1usize;
    for (idx, ch) in text.chars().enumerate() {
        if idx >= cursor {
            break;
        }
        if ch == '\n' {
            row += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (row, col)
}

static SYNTAX_SET: std::sync::LazyLock<syntect::parsing::SyntaxSet> =
    std::sync::LazyLock::new(syntect::parsing::SyntaxSet::load_defaults_newlines);
static THEME_SET: std::sync::LazyLock<syntect::highlighting::ThemeSet> =
    std::sync::LazyLock::new(syntect::highlighting::ThemeSet::load_defaults);

fn apply_theme(ctx: &egui::Context, colors: &theme::ThemeColors) {
    // egui keeps separate light and dark styles and, on macOS, follows the
    // system. Style the slot that matches our background, or a light system
    // button keeps its light fill under our light text.
    let dark = colors.preview_bg.r + colors.preview_bg.g + colors.preview_bg.b < 1.5;
    ctx.set_theme(if dark {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    });
    let mut style = (*ctx.global_style()).clone();
    style.spacing.item_spacing = egui::Vec2::new(8.0, 6.0);
    style.spacing.window_margin = egui::Margin::same(8);
    style.visuals.dark_mode = dark;
    style.visuals.text_options.alpha_from_coverage = if dark {
        egui::epaint::AlphaFromCoverage::DARK_MODE_DEFAULT
    } else {
        egui::epaint::AlphaFromCoverage::LIGHT_MODE_DEFAULT
    };
    style.visuals.window_fill = color32(colors.preview_bg);
    style.visuals.panel_fill = color32(colors.preview_bg);
    style.visuals.extreme_bg_color = egui::Color32::TRANSPARENT;
    style.visuals.text_edit_bg_color = Some(egui::Color32::TRANSPARENT);
    style.visuals.window_stroke.color = color32(colors.panel_border_inactive);
    style.visuals.window_corner_radius = egui::CornerRadius::same(6);
    style.visuals.menu_corner_radius = egui::CornerRadius::same(6);
    style.visuals.faint_bg_color = color32(colors.divider);
    style.visuals.code_bg_color = color32(colors.footer_bg);
    // Text selection
    style.visuals.selection.bg_fill = egui::Color32::from_rgba_unmultiplied(40, 80, 180, 180);
    style.visuals.selection.stroke = egui::Stroke::new(0.0_f32, egui::Color32::WHITE);
    // Combo buttons paint weak_bg_fill, not bg_fill.
    let fill = |widget: &mut egui::style::WidgetVisuals, bg, fg| {
        let bg = color32(bg);
        widget.weak_bg_fill = bg;
        widget.bg_fill = bg;
        widget.fg_stroke.color = color32(fg);
        widget.bg_stroke = egui::Stroke::NONE;
    };
    fill(
        &mut style.visuals.widgets.inactive,
        colors.preview_bg,
        colors.row_fg_inactive,
    );
    fill(
        &mut style.visuals.widgets.active,
        colors.row_bg_selected_active,
        colors.row_fg_selected,
    );
    fill(
        &mut style.visuals.widgets.hovered,
        colors.row_bg_selected_inactive,
        colors.row_fg_active,
    );
    fill(
        &mut style.visuals.widgets.open,
        colors.preview_bg,
        colors.row_fg_active,
    );
    style.visuals.widgets.noninteractive.bg_stroke = egui::Stroke::NONE;
    style.visuals.hyperlink_color = color32(colors.panel_border_active);
    style.visuals.override_text_color = Some(color32(colors.row_fg_active));
    #[cfg(debug_assertions)]
    {
        style.debug.warn_if_rect_changes_id = false;
    }
    ctx.set_global_style(style);
    ctx.options_mut(|opt| opt.warn_on_id_clash = false);
}

fn app_icon() -> Option<winit::window::Icon> {
    let size = 32u32;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    for y in 0..size {
        for x in 0..size {
            let idx = ((y * size + x) * 4) as usize;
            let (r, g, b) = if x == 0 || y == 0 || x == size - 1 || y == size - 1 {
                (40, 60, 90)
            } else if x == size / 2 {
                (70, 90, 120)
            } else if x < size / 2 {
                (35, 45, 65)
            } else {
                (28, 38, 55)
            };
            rgba[idx] = r;
            rgba[idx + 1] = g;
            rgba[idx + 2] = b;
            rgba[idx + 3] = 255;
        }
    }
    winit::window::Icon::from_rgba(rgba, size, size).ok()
}

fn pick_theme(theme_kind: theme::ThemeKind) -> &'static syntect::highlighting::Theme {
    let themes = &THEME_SET.themes;
    let key = match theme_kind {
        theme::ThemeKind::Dark => "base16-ocean.dark",
        theme::ThemeKind::Light => "InspiredGitHub",
    };
    themes
        .get(key)
        .or_else(|| themes.values().next())
        .expect("syntect theme")
}

fn highlight_text_job(
    text: &str,
    extension: Option<&str>,
    theme_kind: theme::ThemeKind,
) -> egui::text::LayoutJob {
    let ext = extension.map(|ext| ext.to_ascii_lowercase());
    if ext.as_deref() == Some("toml") {
        return fileman::syntax::toml::highlight_toml_job(text, theme_kind);
    }
    if matches!(ext.as_deref(), Some("cmake" | "cmakelists.txt")) {
        return fileman::syntax::cmake::highlight_cmake_job(text, theme_kind);
    }
    if ext.as_deref() == Some("nix") {
        return fileman::syntax::nix::highlight_nix_job(text, theme_kind);
    }
    if ext.as_deref() == Some("ron") {
        return fileman::syntax::ron::highlight_ron_job(text, theme_kind);
    }
    if ext.as_deref() == Some("csv") {
        return fileman::syntax::csv::highlight_csv_job(text, theme_kind, b',');
    }
    if ext.as_deref() == Some("tsv") {
        return fileman::syntax::csv::highlight_csv_job(text, theme_kind, b'\t');
    }
    let by_name_ci = |name: &str| {
        let needle = name.to_ascii_lowercase();
        SYNTAX_SET
            .syntaxes()
            .iter()
            .find(|s| s.name.to_ascii_lowercase().contains(&needle))
    };
    let syntax = ext
        .as_deref()
        .and_then(|ext| SYNTAX_SET.find_syntax_by_extension(ext))
        .or_else(|| {
            ext.as_deref().and_then(|ext| match ext {
                "toml" => by_name_ci("toml"),
                "yml" | "yaml" => by_name_ci("yaml"),
                "rs" => SYNTAX_SET.find_syntax_by_name("Rust"),
                "md" | "mdown" | "markdown" => SYNTAX_SET.find_syntax_by_name("Markdown"),
                "json" | "gltf" | "geojson" | "jsonl" | "webmanifest" => {
                    SYNTAX_SET.find_syntax_by_name("JSON")
                }
                "js" | "mjs" | "cjs" | "jsx" => SYNTAX_SET.find_syntax_by_name("JavaScript"),
                "ts" | "mts" | "cts" | "tsx" => SYNTAX_SET.find_syntax_by_name("TypeScript"),
                "css" => SYNTAX_SET.find_syntax_by_name("CSS"),
                "html" | "htm" | "xhtml" => SYNTAX_SET.find_syntax_by_name("HTML"),
                "svg" | "plist" | "xsl" | "xslt" => SYNTAX_SET.find_syntax_by_name("XML"),
                "glsl" | "vert" | "frag" | "hlsl" | "metal" | "wgsl" => {
                    SYNTAX_SET.find_syntax_by_name("C")
                }
                // Extensionless filenames (lowercased by caller)
                "makefile" | "gnumakefile" => SYNTAX_SET.find_syntax_by_name("Makefile"),
                "dockerfile" => by_name_ci("bash"),
                "vagrantfile" | "rakefile" | "gemfile" | "guardfile" | "fastfile" => {
                    SYNTAX_SET.find_syntax_by_name("Ruby")
                }
                _ => None,
            })
        })
        .or_else(|| SYNTAX_SET.find_syntax_by_first_line(text))
        .unwrap_or_else(|| SYNTAX_SET.find_syntax_plain_text());
    let mut highlighter = syntect::easy::HighlightLines::new(syntax, pick_theme(theme_kind));
    let mut job = egui::text::LayoutJob::default();
    for line in syntect::util::LinesWithEndings::from(text) {
        let ranges = highlighter
            .highlight_line(line, &SYNTAX_SET)
            .unwrap_or_else(|_| vec![(syntect::highlighting::Style::default(), line)]);
        for (style, piece) in ranges {
            let color = egui::Color32::from_rgba_unmultiplied(
                style.foreground.r,
                style.foreground.g,
                style.foreground.b,
                style.foreground.a,
            );
            let background = egui::Color32::TRANSPARENT;
            let format = egui::TextFormat {
                font_id: egui::FontId::monospace(13.0),
                color,
                background,
                ..Default::default()
            };
            job.append(piece, 0.0, format);
        }
    }
    job
}

fn hash_text(text: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

fn surface_error_help() -> &'static str {
    "Blade-graphics could not find a supported GPU backend.\n\
Try one of:\n\
  - Install Vulkan drivers for your GPU and re-run.\n\
  - Build with GLES fallback: RUSTFLAGS=\"--cfg gles\" cargo run\n\
On Linux in CI or headless environments, Vulkan is often unavailable."
}

/// Show a fatal error to the user via a native message box, then exit.
/// Critical for GUI-subsystem apps on Windows that have no attached stderr:
/// without a dialog the process would just exit silently after a failed
/// GPU/surface init, with the only diagnostic going nowhere.
///
/// Also writes the same text to a crash file in the user's temp dir so a
/// later session (or a support request) can recover the message.
fn fatal_error_dialog(title: &str, body: &str) {
    let full = format!("{title}\n\n{body}");
    eprintln!("{full}");

    let temp = std::env::temp_dir().join("fileman_crash.txt");
    let _ = std::fs::write(&temp, &full);

    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
        // Convert to UTF-16 NUL-terminated for MessageBoxW.
        let to_wide =
            |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
        let wide_title = to_wide(title);
        let wide_body = to_wide(body);
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                wide_body.as_ptr(),
                wide_title.as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }
    #[cfg(target_os = "macos")]
    {
        // AppleScript dialog via osascript — no extra deps.
        let escaped = body.replace('\\', "\\\\").replace('"', "\\\"");
        let script = format!(
            "display dialog \"{escaped}\" with title \"{title}\" buttons {{\"OK\"}} with icon stop"
        );
        let _ = std::process::Command::new("osascript")
            .arg("-e")
            .arg(&script)
            .status();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // Try common Linux dialog tools in order. Each takes the body as
        // an arg or via stdin; if none are present, the eprintln + crash
        // file above is the only surface — but a terminal user invoking
        // fileman from a shell will see the eprintln there.
        let tried = [
            (
                "zenity",
                vec![
                    "--error".to_string(),
                    "--title".to_string(),
                    title.to_string(),
                    "--text".to_string(),
                    body.to_string(),
                ],
            ),
            (
                "kdialog",
                vec![
                    "--title".to_string(),
                    title.to_string(),
                    "--error".to_string(),
                    body.to_string(),
                ],
            ),
            (
                "xmessage",
                vec!["-center".to_string(), format!("{title}\n\n{body}")],
            ),
        ];
        for (bin, args) in tried {
            if std::process::Command::new(bin).args(&args).status().is_ok() {
                break;
            }
        }
    }
}

/// Path broken into segments for breadcrumb-style header rendering.
pub struct PathSegments {
    /// Lead-in displayed before the first separator (e.g. "host:", drive
    /// letter on Windows, "archive.zip!"). Always rendered in the regular
    /// header color and not prefixed by a separator.
    pub prefix: String,
    /// Path segments — rendered separated by a colored ▸ glyph.
    pub segments: Vec<String>,
}

pub fn panel_path_segments(panel: &app_state::PanelState) -> PathSegments {
    let browser = panel.browser();
    let mode = &browser.browser_mode;
    match mode {
        core::BrowserMode::Fs => {
            let path = browser.current_path.to_string_lossy();
            let mut segments: Vec<String> = path
                .split(['/', '\\'])
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect();
            let prefix = if path.starts_with('/') {
                String::new()
            } else if let Some(rest) = path.strip_prefix("\\\\") {
                let mut parts = rest.splitn(2, ['/', '\\']);
                let server = parts.next().unwrap_or("");
                format!("\\\\{server}")
            } else if path.len() >= 2 && path.as_bytes()[1] == b':' {
                let drive = segments.first().cloned().unwrap_or_default();
                if !segments.is_empty() {
                    segments.remove(0);
                }
                drive
            } else {
                String::new()
            };
            PathSegments { prefix, segments }
        }
        core::BrowserMode::Remote { host, path } => {
            let segments = path
                .split('/')
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect();
            PathSegments {
                prefix: format!("{host}:"),
                segments,
            }
        }
        core::BrowserMode::Container {
            kind,
            archive_path,
            cwd,
            root,
        } => {
            let archive_name = archive_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("archive")
                .to_string();
            let _ = kind;
            let inner = if let Some(root) = root.as_ref()
                && !root.is_empty()
                && cwd.starts_with(root)
            {
                cwd[root.len()..].trim_start_matches('/').to_string()
            } else {
                cwd.clone()
            };
            let segments = inner
                .split('/')
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect();
            PathSegments {
                prefix: format!("{archive_name}!"),
                segments,
            }
        }
        core::BrowserMode::Search { .. } => PathSegments {
            prefix: panel_path_display(panel),
            segments: Vec::new(),
        },
    }
}

/// Bring a Theme into agreement with a ThemePref. The theme keeps its
/// loaded externals; only the active selection changes.
pub fn apply_theme_preference(theme: &mut theme::Theme, pref: &fileman::settings::ThemePref) {
    match pref {
        fileman::settings::ThemePref::Dark => {
            theme.kind = theme::ThemeKind::Dark;
            theme.selected_external = None;
        }
        fileman::settings::ThemePref::Light => {
            theme.kind = theme::ThemeKind::Light;
            theme.selected_external = None;
        }
        fileman::settings::ThemePref::External(name) => {
            if let Some(idx) = theme.external.iter().position(|(n, _)| n == name) {
                theme.selected_external = Some(idx);
            } else {
                // Named external missing — fall back to Dark without losing
                // the user's preference (don't overwrite on next save).
                theme.kind = theme::ThemeKind::Dark;
                theme.selected_external = None;
            }
        }
    }
}

/// Encode the current theme selection as a serializable preference.
pub fn current_theme_preference(theme: &theme::Theme) -> fileman::settings::ThemePref {
    if let Some(idx) = theme.selected_external
        && let Some((name, _)) = theme.external.get(idx)
    {
        return fileman::settings::ThemePref::External(name.clone());
    }
    match theme.kind {
        theme::ThemeKind::Dark => fileman::settings::ThemePref::Dark,
        theme::ThemeKind::Light => fileman::settings::ThemePref::Light,
    }
}

fn panel_path_display(panel: &app_state::PanelState) -> String {
    let browser = panel.browser();
    let app_state::BrowserState {
        browser_mode: ref mode,
        ..
    } = *browser;
    match mode {
        core::BrowserMode::Fs => browser.current_path.to_string_lossy().into_owned(),
        core::BrowserMode::Remote { host, path } => {
            format!("{host}:{path}")
        }
        core::BrowserMode::Container {
            kind,
            archive_path,
            cwd,
            root,
        } => {
            let display_cwd = if let Some(root) = root.as_ref()
                && !root.is_empty()
                && cwd.starts_with(root)
            {
                cwd[root.len()..].trim_start_matches('/').to_string()
            } else {
                cwd.clone()
            };
            core::container_display_path(*kind, archive_path, &display_cwd)
        }
        core::BrowserMode::Search {
            root,
            query,
            mode,
            case,
        } => {
            let mode_label = match mode {
                core::SearchMode::Name => "name",
                core::SearchMode::Content => "content",
            };
            let case_label = match case {
                core::SearchCase::Sensitive => "Aa",
                core::SearchCase::Insensitive => "aA",
            };
            format!(
                "Search ({mode_label}/{case_label}): \"{query}\" in {}",
                root.to_string_lossy()
            )
        }
    }
}

fn cmp_option_u64(a: Option<u64>, b: Option<u64>, descending: bool) -> Ordering {
    match (a, b) {
        (Some(av), Some(bv)) => {
            if descending {
                bv.cmp(&av)
            } else {
                av.cmp(&bv)
            }
        }
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
    }
}

/// Suffix after the last dot. A leading dot is part of the name, so
/// `.gitignore` has no extension.
fn file_extension(name: &str) -> &str {
    match name.rfind('.') {
        Some(index) if index > 0 => &name[index + 1..],
        _ => "",
    }
}

fn cmp_extension(a: &str, b: &str, descending: bool) -> Ordering {
    let ord = file_extension(a)
        .to_ascii_lowercase()
        .cmp(&file_extension(b).to_ascii_lowercase());
    if descending { ord.reverse() } else { ord }
}

fn sort_entries(entries: &mut Vec<core::DirEntry>, mode: core::SortMode, descending: bool) {
    if mode == core::SortMode::Raw {
        return;
    }

    let parent_index = entries.iter().position(|entry| entry.name == "..");
    let parent = parent_index.map(|idx| entries.remove(idx));

    entries.sort_by(|a, b| {
        if a.is_dir != b.is_dir {
            return b.is_dir.cmp(&a.is_dir);
        }
        let mut ord = match mode {
            core::SortMode::Name => {
                if descending {
                    b.name.cmp(&a.name)
                } else {
                    a.name.cmp(&b.name)
                }
            }
            core::SortMode::Extension => cmp_extension(&a.name, &b.name, descending),
            core::SortMode::Date => cmp_option_u64(a.modified, b.modified, descending),
            core::SortMode::Size => {
                if a.is_dir && b.is_dir {
                    if descending {
                        b.name.cmp(&a.name)
                    } else {
                        a.name.cmp(&b.name)
                    }
                } else {
                    cmp_option_u64(a.size, b.size, descending)
                }
            }
            core::SortMode::Raw => Ordering::Equal,
        };
        if ord == Ordering::Equal {
            ord = if descending {
                b.name.cmp(&a.name)
            } else {
                a.name.cmp(&b.name)
            };
        }
        ord
    });

    if let Some(parent) = parent {
        entries.insert(0, parent);
    }
}

fn resort_browser_entries(browser: &mut app_state::BrowserState) {
    let requery = lift_folder_narrow(browser);
    let selected_name = browser
        .entries
        .get(browser.selected_index)
        .map(|entry| entry.name.clone());
    sort_entries(&mut browser.entries, browser.sort_mode, browser.sort_desc);
    if let Some(name) = selected_name
        && let Some(idx) = browser.entries.iter().position(|entry| entry.name == name)
    {
        browser.selected_index = idx;
    }
    if browser.selected_index < browser.top_index {
        browser.top_index = browser.selected_index;
    }
    if let Some(query) = requery {
        publish_folder_narrow(browser, &query);
    }
}

fn folder_query_match(name: &str, query: &str) -> bool {
    if name == ".." || query.is_empty() {
        return false;
    }
    name.to_ascii_lowercase()
        .starts_with(&query.to_ascii_lowercase())
}

/// Prefix matches first. A fragment that is not a prefix still matches
/// anywhere in the name, so "load" finds Downloads. `..` is skipped.
fn folder_query_matches<'a>(entries: &'a [core::DirEntry], query: &str) -> Vec<&'a core::DirEntry> {
    let prefix: Vec<&core::DirEntry> = entries
        .iter()
        .filter(|entry| folder_query_match(&entry.name, query))
        .collect();
    if !prefix.is_empty() {
        return prefix;
    }
    let query = query.to_ascii_lowercase();
    entries
        .iter()
        .filter(|entry| entry.name != ".." && entry.name.to_ascii_lowercase().contains(&query))
        .collect()
}

/// Put the full listing back and report the query that was narrowing it.
fn lift_folder_narrow(browser: &mut app_state::BrowserState) -> Option<String> {
    let narrow = browser.folder_narrow.take()?;
    if narrow.dir_token != browser.dir_token {
        return None;
    }
    let selected = browser
        .entries
        .get(browser.selected_index)
        .map(|entry| entry.name.clone());
    browser.entries = narrow.entries;
    let name = selected.unwrap_or(narrow.anchor);
    if let Some(idx) = browser.entries.iter().position(|entry| entry.name == name) {
        browser.selected_index = idx;
    }
    Some(narrow.query)
}

fn publish_folder_narrow(browser: &mut app_state::BrowserState, query: &str) {
    let query = query.trim();
    if query.is_empty() {
        return;
    }
    if let Some(ref narrow) = browser.folder_narrow
        && narrow.query == query
        && narrow.dir_token == browser.dir_token
    {
        return;
    }
    let selected_name = browser
        .entries
        .get(browser.selected_index)
        .map(|entry| entry.name.clone());
    let source = match browser.folder_narrow.take() {
        Some(narrow) if narrow.dir_token == browser.dir_token => narrow.entries,
        _ => std::mem::take(&mut browser.entries),
    };
    let anchor = selected_name.clone().unwrap_or_default();
    let filtered: Vec<core::DirEntry> = folder_query_matches(&source, query)
        .into_iter()
        .cloned()
        .collect();
    let idx = selected_name
        .and_then(|name| filtered.iter().position(|entry| entry.name == name))
        .unwrap_or(0);
    let anchor = filtered
        .get(idx)
        .map(|entry| entry.name.clone())
        .unwrap_or(anchor);
    let len = filtered.len();
    browser.entries = filtered;
    browser.selected_index = if len == 0 { 0 } else { idx.min(len - 1) };
    if browser.selected_index < browser.top_index {
        browser.top_index = browser.selected_index;
    }
    browser.folder_narrow = Some(app_state::FolderNarrow {
        entries: source,
        query: query.to_string(),
        dir_token: browser.dir_token,
        anchor,
    });
}

pub(crate) fn restore_folder_narrow(browser: &mut app_state::BrowserState) {
    let Some(narrow) = browser.folder_narrow.take() else {
        return;
    };
    if matches!(browser.browser_mode, core::BrowserMode::Search { .. })
        || narrow.dir_token != browser.dir_token
    {
        return;
    }
    let selected = browser
        .entries
        .get(browser.selected_index)
        .map(|entry| entry.name.clone());
    browser.entries = narrow.entries;
    let name = selected.unwrap_or(narrow.anchor);
    if let Some(idx) = browser.entries.iter().position(|entry| entry.name == name) {
        browser.selected_index = idx;
    } else if !browser.entries.is_empty() && browser.selected_index >= browser.entries.len() {
        browser.selected_index = browser.entries.len() - 1;
    }
    if browser.selected_index < browser.top_index {
        browser.top_index = browser.selected_index;
    }
}

pub(crate) fn sync_folder_narrow(app: &mut app_state::AppState) {
    let query = app.search_query.trim().to_string();
    let want = app.search_ui == app_state::SearchUiState::Open
        && app.search_mode == core::SearchMode::Name
        && !query.is_empty();
    let active = app.active_panel;
    for side in [core::ActivePanel::Left, core::ActivePanel::Right] {
        let panel = app.panel_mut(side);
        let active_tab = panel.active_tab;
        for (idx, browser) in panel.tabs.iter_mut().enumerate() {
            let folder = matches!(
                browser.browser_mode,
                core::BrowserMode::Fs
                    | core::BrowserMode::Remote { .. }
                    | core::BrowserMode::Container { .. }
            );
            if want && side == active && idx == active_tab && folder {
                publish_folder_narrow(browser, &query);
            } else {
                restore_folder_narrow(browser);
            }
        }
    }
}

fn sort_mode_label(mode: core::SortMode) -> &'static str {
    match mode {
        core::SortMode::Name => "Name",
        core::SortMode::Extension => "Extension",
        core::SortMode::Date => "Date",
        core::SortMode::Size => "Size",
        core::SortMode::Raw => "Raw",
    }
}

fn hexdump_job(
    bytes: &[u8],
    width: usize,
    colors: &theme::ThemeColors,
    ui: &egui::Ui,
) -> egui::text::LayoutJob {
    let width = width.clamp(4, 32);
    let font_id = egui::TextStyle::Monospace.resolve(ui.style());
    let offset_color = color32(colors.row_fg_inactive);
    let hex_color = color32(colors.row_fg_active);
    let ascii_color = color32(colors.row_fg_inactive);
    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = f32::INFINITY;
    job.wrap.break_anywhere = false;

    let offset_format = egui::TextFormat {
        font_id: font_id.clone(),
        color: offset_color,
        ..Default::default()
    };
    let hex_format = egui::TextFormat {
        font_id: font_id.clone(),
        color: hex_color,
        ..Default::default()
    };
    let ascii_format = egui::TextFormat {
        font_id,
        color: ascii_color,
        ..Default::default()
    };

    let mut offset = 0usize;
    for chunk in bytes.chunks(width) {
        let mut line = String::new();
        line.push_str(&format!("{:08x}: ", offset));
        job.append(&line, 0.0, offset_format.clone());

        let mut hex = String::new();
        for i in 0..width {
            if i < chunk.len() {
                hex.push_str(&format!("{:02x} ", chunk[i]));
            } else {
                hex.push_str("   ");
            }
            if i == (width / 2).saturating_sub(1) {
                hex.push(' ');
            }
        }
        job.append(&hex, 0.0, hex_format.clone());

        let mut ascii = String::new();
        ascii.push(' ');
        for &b in chunk {
            let ch = if (0x20..=0x7e).contains(&b) {
                b as char
            } else {
                '.'
            };
            ascii.push(ch);
        }
        ascii.push('\n');
        job.append(&ascii, 0.0, ascii_format.clone());

        offset += width;
    }

    job
}

/// True if `a` and `b` contain the same entries by name and dir/file kind,
/// regardless of order. Used to suppress the visible re-populate when a
/// cache-refresh confirms a directory hasn't changed. O(n) via a sorted
/// name list; ignores `size`, `modified`, and other metadata that may
/// legitimately drift without the user caring.
fn entries_name_equivalent(a: &[core::DirEntry], b: &[core::DirEntry]) -> bool {
    if a.len() != b.len() || a.is_empty() {
        return false;
    }
    let mut a_keys: Vec<(&str, bool)> = a.iter().map(|e| (e.name.as_str(), e.is_dir)).collect();
    let mut b_keys: Vec<(&str, bool)> = b.iter().map(|e| (e.name.as_str(), e.is_dir)).collect();
    a_keys.sort_unstable();
    b_keys.sort_unstable();
    a_keys == b_keys
}

fn is_hidden_name(name: &str) -> bool {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    base.starts_with('.') && base != ".."
}

fn hide_dotfiles(entries: &mut Vec<core::DirEntry>) {
    entries.retain(|entry| !is_hidden_name(&entry.name));
}

fn clamp_selection(browser: &mut app_state::BrowserState, keep: Option<String>) {
    if let Some(ref name) = keep
        && let Some(idx) = browser.entries.iter().position(|entry| entry.name == *name)
    {
        browser.selected_index = idx;
    } else if browser.entries.is_empty() {
        browser.selected_index = 0;
    } else if browser.selected_index >= browser.entries.len() {
        browser.selected_index = browser.entries.len() - 1;
    }
    if browser.selected_index < browser.top_index {
        browser.top_index = browser.selected_index;
    }
}

fn conceal_browser(browser: &mut app_state::BrowserState) {
    let keep = browser
        .entries
        .get(browser.selected_index)
        .map(|entry| entry.name.clone());
    hide_dotfiles(&mut browser.entries);
    if let Some(ref mut narrow) = browser.folder_narrow {
        hide_dotfiles(&mut narrow.entries);
    }
    for cached in &mut browser.parent_cache {
        hide_dotfiles(&mut cached.entries);
        if cached.selected_index >= cached.entries.len() {
            cached.selected_index = cached.entries.len().saturating_sub(1);
        }
    }
    clamp_selection(browser, keep);
}

fn conceal_hidden(app: &mut app_state::AppState) {
    for side in [core::ActivePanel::Left, core::ActivePanel::Right] {
        for browser in &mut app.panel_mut(side).tabs {
            conceal_browser(browser);
        }
    }
    for cache in app.container_dir_cache.values_mut() {
        hide_dotfiles(&mut cache.entries);
        if cache.selected_index >= cache.entries.len() {
            cache.selected_index = cache.entries.len().saturating_sub(1);
        }
    }
}

fn reveal_hidden(app: &mut app_state::AppState) {
    app.container_dir_cache.clear();
    for side in [core::ActivePanel::Left, core::ActivePanel::Right] {
        let active = app.panel(side).active_tab;
        let count = app.panel(side).tabs.len();
        for index in 0..count {
            app.panel_mut(side).active_tab = index;
            app.panel_mut(side).browser_mut().parent_cache.clear();
            let search = matches!(
                app.panel(side).browser().browser_mode,
                core::BrowserMode::Search { .. }
            );
            if !search {
                reload_panel(app, side);
            }
        }
        app.panel_mut(side).active_tab = active;
    }
}

pub(crate) fn apply_view_options(
    app: &mut app_state::AppState,
    show_hidden: bool,
    auto_sizes: bool,
) {
    let hidden_changed = app.settings.show_hidden != show_hidden;
    let sizes_changed = app.settings.auto_sizes != auto_sizes;
    if !hidden_changed && !sizes_changed {
        return;
    }
    app.settings.show_hidden = show_hidden;
    app.settings.auto_sizes = auto_sizes;
    if hidden_changed {
        if show_hidden {
            reveal_hidden(app);
        } else {
            conceal_hidden(app);
        }
    }
    if sizes_changed && auto_sizes {
        app.auto_size_queued = None;
    }
    if let Err(err) = fileman::settings::save(&app.settings) {
        app.record_error("settings", format!("save failed: {err}"));
    }
}

fn cancel_auto_sizes(app: &mut app_state::AppState) {
    app.dir_size_gen
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    app.remote_dir_size_gen
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    app.dir_size_pending.clear();
    app.remote_dir_size_pending.clear();
    app.auto_size_queued = None;
}

enum FolderSizes {
    /// Every folder, including ones that already show a total.
    Refresh,
    /// Folders that still have no size.
    Missing,
}

fn queue_folder_sizes(app: &mut app_state::AppState, which: FolderSizes) -> bool {
    let side = app.active_panel;
    let local_gen = app.dir_size_gen.load(std::sync::atomic::Ordering::Relaxed);
    let remote_gen = app
        .remote_dir_size_gen
        .load(std::sync::atomic::Ordering::Relaxed);
    let jobs: Vec<core::EntryLocation> = {
        let browser = app.panel(side).browser();
        browser
            .entries
            .iter()
            .filter(|entry| {
                entry.is_dir
                    && entry.name != ".."
                    && match which {
                        FolderSizes::Refresh => true,
                        FolderSizes::Missing => entry.size.is_none(),
                    }
            })
            .map(|entry| entry.location.clone())
            .collect()
    };
    let mut queued = false;
    let mut local_paths = Vec::new();
    for location in jobs {
        match location {
            core::EntryLocation::Fs(path) => {
                if app.dir_size_pending.insert(path.clone()) {
                    local_paths.push(path);
                    queued = true;
                }
            }
            core::EntryLocation::Remote { host, path } => {
                if app
                    .remote_dir_size_pending
                    .insert((host.clone(), path.clone()))
                {
                    let _ = app.remote_dir_size_tx.send((remote_gen, host, path));
                    queued = true;
                }
            }
            core::EntryLocation::Container { .. } => {}
        }
    }
    if !local_paths.is_empty() {
        let _ = app.dir_size_tx.send((local_gen, local_paths));
    }
    queued
}

/// Queue a size for every folder on the active panel. Leaving that view
/// skips walks that have not started.
fn sync_auto_sizes(app: &mut app_state::AppState) -> bool {
    if !app.settings.auto_sizes {
        if app.auto_size_queued.take().is_some() {
            cancel_auto_sizes(app);
            return true;
        }
        return false;
    }
    let side = app.active_panel;
    let (token, loading) = {
        let browser = app.panel(side).browser();
        (browser.dir_token, browser.load.is_loading())
    };
    let view = (side, token);
    if loading {
        if app.auto_size_queued.is_some() && app.auto_size_queued != Some(view) {
            cancel_auto_sizes(app);
            return true;
        }
        return false;
    }
    if app.auto_size_queued == Some(view) {
        return queue_folder_sizes(app, FolderSizes::Missing);
    }
    cancel_auto_sizes(app);
    app.auto_size_queued = Some(view);
    queue_folder_sizes(app, FolderSizes::Refresh)
}

fn apply_dir_batch(
    browser: &mut app_state::BrowserState,
    batch: core::DirBatch,
    show_hidden: bool,
) {
    // A name filter is showing a subset. Append and replace have to land on
    // the full listing; the next sync publishes the subset again.
    if matches!(
        &batch,
        core::DirBatch::Append(_) | core::DirBatch::Replace(_)
    ) {
        let _ = lift_folder_narrow(browser);
    }
    let prior_index = browser.selected_index;
    let prior_selection = browser.entries.get(prior_index).map(|e| e.name.clone());

    match batch {
        core::DirBatch::Loading => {
            // Already Loading at this point (we drained from its rx); just clear progress.
            if let app_state::LoadState::Loading {
                ref mut progress, ..
            } = browser.load
            {
                *progress = None;
            }
            return;
        }
        core::DirBatch::DirectoryModified(mtime) => {
            browser.listing_mtime = Some(mtime);
            return;
        }
        core::DirBatch::ContainerRoot(root) => {
            browser.container_root = root;
            if let core::BrowserMode::Container {
                kind,
                archive_path,
                cwd,
                ..
            } = &browser.browser_mode
            {
                browser.browser_mode = core::BrowserMode::Container {
                    kind: *kind,
                    archive_path: archive_path.clone(),
                    cwd: cwd.clone(),
                    root: browser.container_root.clone(),
                };
            }
            return;
        }
        core::DirBatch::Error(message) => {
            let mut entries = Vec::new();
            if let core::BrowserMode::Remote { ref host, ref path } = browser.browser_mode {
                // Produce a remote ".." entry pointing to parent remote dir
                let parent_path = if path == "/" || path.is_empty() {
                    "/".to_string()
                } else {
                    let trimmed = path.trim_end_matches('/');
                    match trimmed.rfind('/') {
                        Some(0) => "/".to_string(),
                        Some(pos) => trimmed[..pos].to_string(),
                        None => "/".to_string(),
                    }
                };
                if path != "/" {
                    entries.push(core::DirEntry {
                        name: "..".to_string(),
                        is_dir: true,
                        is_symlink: false,
                        link_target: None,
                        location: core::EntryLocation::Remote {
                            host: host.clone(),
                            path: parent_path,
                        },
                        size: None,
                        modified: None,
                    });
                }
            } else if let Some(parent) = browser.current_path.parent() {
                entries.push(core::DirEntry {
                    name: "..".to_string(),
                    is_dir: true,
                    is_symlink: false,
                    link_target: None,
                    location: core::EntryLocation::Fs(parent.to_path_buf()),
                    size: None,
                    modified: None,
                });
            }
            entries.push(core::DirEntry {
                name: message,
                is_dir: false,
                is_symlink: false,
                link_target: None,
                location: core::EntryLocation::Fs(browser.current_path.clone()),
                size: None,
                modified: None,
            });
            browser.entries = entries;
            browser.selected_index = 0;
            browser.top_index = 0;
            browser.load.finish();
            return;
        }
        core::DirBatch::Progress { loaded, total } => {
            browser.load.set_progress(loaded, total);
            return;
        }
        core::DirBatch::Append(mut new_entries) => {
            if !show_hidden {
                hide_dotfiles(&mut new_entries);
            }
            browser.entries.append(&mut new_entries);
            // loading flag stays true — cleared when the channel disconnects
        }
        core::DirBatch::Replace(mut new_entries) => {
            if !show_hidden {
                hide_dotfiles(&mut new_entries);
            }
            // Skip the swap if the fresh listing is name-equivalent to what
            // we already show. This eliminates the visible "re-populate"
            // when a cache-refresh confirms the directory hasn't changed —
            // the user sees zero disruption. Cheap: O(n) over a single
            // pass once lengths match.
            if entries_name_equivalent(&browser.entries, &new_entries) {
                return;
            }
            browser.entries = new_entries;
            browser.selected_index = 0;
            // loading flag stays true — cleared when the channel disconnects
        }
        core::DirBatch::ConnectionError(_message) => {
            // A dropped session is usually transient (sleep, roaming Wi-Fi).
            // Keep the last-known listing on screen instead of replacing it with
            // an error, and just stop the spinner. pump_async evicts the session
            // and auto-reconnects, refreshing this directory in place; a genuine
            // failure is surfaced only if that reconnect can't re-establish the
            // session (see the SFTP connect-result handler).
            browser.load.finish();
            return;
        }
    }

    let restore_name = browser.prefer_select_name.clone().or(prior_selection);
    sort_entries(&mut browser.entries, browser.sort_mode, browser.sort_desc);
    if let Some(ref pref) = restore_name
        && let Some(idx) = browser.entries.iter().position(|e| e.name == *pref)
    {
        browser.selected_index = idx;
        // Only consume the preference once the entry is found
        if browser.prefer_select_name.as_deref() == Some(pref.as_str()) {
            browser.prefer_select_name = None;
        }
    } else if !browser.entries.is_empty() {
        // Name not found (e.g. item was deleted): clamp to same position
        browser.selected_index = prior_index.min(browser.entries.len() - 1);
    }
    if browser.selected_index < browser.top_index {
        browser.top_index = browser.selected_index;
    }
}

pub(crate) fn apply_dir_size_notes(
    app: &mut app_state::AppState,
    epoch: u64,
    notes: Vec<workers::DirSizeNote>,
) -> bool {
    if epoch != workers::MANUAL_DIR_SIZE
        && epoch != app.dir_size_gen.load(std::sync::atomic::Ordering::Relaxed)
    {
        return false;
    }
    let mut changed = false;
    let mut resort = [false; 2];
    for note in notes {
        let done = matches!(note.kind, workers::DirSizeKind::Done);
        if !done && note.bytes == 0 {
            continue;
        }
        changed = true;
        if done {
            app.dir_size_pending.remove(&note.path);
            app.dir_size_partial.remove(&note.path);
            app.dir_sizes.insert(note.path.clone(), note.bytes);
        } else {
            // Drop a previous final so a reload cannot show it as complete
            // while this walk is still reporting a lower bound.
            app.dir_sizes.remove(&note.path);
            app.dir_size_partial.insert(note.path.clone());
        }
        for (index, side) in [core::ActivePanel::Left, core::ActivePanel::Right]
            .into_iter()
            .enumerate()
        {
            let browser = app.panel_mut(side).browser_mut();
            let mut updated = false;
            for entry in &mut browser.entries {
                if entry.is_dir
                    && let core::EntryLocation::Fs(ref path) = entry.location
                    && *path == note.path
                {
                    entry.size = Some(note.bytes);
                    updated = true;
                }
            }
            if updated && browser.sort_mode == core::SortMode::Size {
                resort[index] = true;
            }
        }
    }
    for (index, side) in [core::ActivePanel::Left, core::ActivePanel::Right]
        .into_iter()
        .enumerate()
    {
        if resort[index] {
            resort_browser_entries(app.panel_mut(side).browser_mut());
        }
    }
    changed
}

fn pump_async(app: &mut app_state::AppState) -> bool {
    let mut changed = false;
    let show_hidden = app.settings.show_hidden;
    let mut stale_sessions: Vec<String> = Vec::new();
    let mut reconnect_panels: Vec<(core::ActivePanel, String, String)> = Vec::new();
    for side in [core::ActivePanel::Left, core::ActivePanel::Right] {
        let panel = app.panel_mut(side);
        let browser = panel.browser_mut();
        // Discard stale loads: a load whose token no longer matches the
        // browser's current dir_token belongs to a previous navigation and
        // must not be applied (would clobber the new directory's entries).
        if let Some(token) = browser.load.token()
            && token != browser.dir_token
        {
            browser.load.finish();
            changed = true;
        }
        let (batches, terminated) = browser.load.drain_batches(8);
        for batch in &batches {
            if let core::DirBatch::ConnectionError(_) = batch
                && let core::BrowserMode::Remote {
                    ref host, ref path, ..
                } = browser.browser_mode
            {
                stale_sessions.push(host.clone());
                reconnect_panels.push((side, host.clone(), path.clone()));
            }
        }
        if !batches.is_empty() {
            changed = true;
            for batch in batches {
                apply_dir_batch(browser, batch, show_hidden);
            }
        }
        if terminated {
            browser.load.finish();
            changed = true;
        }

        // Drain receivers for cached parent directories so their background
        // threads are not blocked and entries accumulate for later restoration.
        for cached in &mut browser.parent_cache {
            let (batches, terminated) = cached.load.drain_batches(8);
            for batch in batches {
                match batch {
                    core::DirBatch::Append(mut new) => {
                        if !show_hidden {
                            hide_dotfiles(&mut new);
                        }
                        cached.entries.append(&mut new);
                    }
                    core::DirBatch::Replace(mut new) => {
                        if !show_hidden {
                            hide_dotfiles(&mut new);
                        }
                        cached.entries = new;
                    }
                    core::DirBatch::Loading => {
                        if let app_state::LoadState::Loading {
                            ref mut progress, ..
                        } = cached.load
                        {
                            *progress = None;
                        }
                    }
                    core::DirBatch::Progress { loaded, total } => {
                        cached.load.set_progress(loaded, total);
                    }
                    core::DirBatch::Error(_) | core::DirBatch::ConnectionError(_) => {
                        cached.load.finish();
                    }
                    core::DirBatch::DirectoryModified(mtime) => {
                        cached.dir_mtime = Some(mtime);
                    }
                    core::DirBatch::ContainerRoot(_) => {}
                }
            }
            if terminated {
                cached.load.finish();
            }
        }
    }

    // Evict stale SFTP sessions that failed during directory listing.
    // The next navigation will trigger a fresh reconnect.
    // Drop removed sessions on a background thread: dropping a session tells
    // its connection thread to stop, and doing that off the UI thread keeps
    // teardown off the frame path.
    if !stale_sessions.is_empty() {
        let mut removed = Vec::new();
        {
            let mut shared = app
                .sftp_sessions_shared
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            for host in stale_sessions {
                if let Some(s) = app.sftp_sessions.remove(&host) {
                    removed.push(s);
                }
                shared.remove(&host);
            }
        }
        if !removed.is_empty() {
            std::thread::spawn(move || drop(removed));
        }
        // A dropped session invalidates every listing we cached from that
        // host before the disconnect. Purge the ancestor caches for the
        // reconnected hosts on both panels so navigating back triggers a
        // fresh remote listing instead of restoring stale entries.
        let stale_hosts: std::collections::HashSet<String> = reconnect_panels
            .iter()
            .map(|(_, host, _)| host.clone())
            .collect();
        for side in [core::ActivePanel::Left, core::ActivePanel::Right] {
            let browser = app.panel_mut(side).browser_mut();
            browser.parent_cache.retain(|cached| {
                !stale_hosts
                    .iter()
                    .any(|host| cached.current_path.starts_with(format!("/sftp/{host}")))
            });
        }
        // Automatically reconnect panels that had stale sessions.
        for (side, host, path) in reconnect_panels {
            navigate_sftp(app, &host, &path, side, app_state::SftpNavIntent::Directory);
        }
    }

    // Poll shared archive indexes for incremental updates
    for side in [core::ActivePanel::Left, core::ActivePanel::Right] {
        let watching = app.panel(side).browser().watching_archive.clone();
        if let Some(ref archive_path) = watching
            && let Some(shared) = app.archive_index.get(archive_path).cloned()
        {
            let (entry_count, complete, root) = {
                let idx = shared.lock().unwrap_or_else(|p| p.into_inner());
                (idx.entries.len(), idx.complete, idx.root.clone())
            };
            let panel = app.panel_mut(side);
            let browser = panel.browser_mut();
            let last_seen = browser.index_last_seen;
            if entry_count > last_seen || complete {
                if let core::BrowserMode::Container {
                    kind,
                    ref archive_path,
                    ref cwd,
                    ..
                } = browser.browser_mode
                {
                    let cwd = cwd.clone();
                    let archive_path = archive_path.clone();
                    let idx = shared.lock().unwrap_or_else(|p| p.into_inner());
                    let mut listing = build_listing_from_index(&idx, &archive_path, kind, &cwd);
                    drop(idx);
                    if !show_hidden {
                        hide_dotfiles(&mut listing);
                    }
                    sort_entries(&mut listing, browser.sort_mode, browser.sort_desc);
                    let _ = lift_folder_narrow(browser);
                    // Only replace entries if the filtered listing actually changed.
                    // The raw index grows with entries from all directories, but
                    // the listing for this cwd may be unchanged. Skipping avoids
                    // disrupting the user's cursor position.
                    let listing_changed = listing.len() != browser.entries.len();
                    if listing_changed {
                        let prior_name = browser
                            .entries
                            .get(browser.selected_index)
                            .map(|e| e.name.clone());
                        let restore_name = browser.prefer_select_name.take().or(prior_name);
                        browser.entries = listing;
                        if let Some(ref pref) = restore_name
                            && let Some(pos) = browser.entries.iter().position(|e| e.name == *pref)
                        {
                            browser.selected_index = pos;
                        }
                        // The re-indexed listing may be shorter than before and
                        // the prior name may be gone; clamp so selected_index
                        // can't dangle past the end and panic on the next access.
                        if browser.selected_index >= browser.entries.len() {
                            browser.selected_index = browser.entries.len().saturating_sub(1);
                        }
                        changed = true;
                    }
                    browser.index_last_seen = entry_count;
                    browser.progress_override = Some((entry_count, None));
                    if let Some(ref root) = root {
                        browser.container_root = Some(root.clone());
                        browser.browser_mode = core::BrowserMode::Container {
                            kind,
                            archive_path: archive_path.clone(),
                            cwd,
                            root: Some(root.clone()),
                        };
                    }
                }
                if complete {
                    let browser = app.panel_mut(side).browser_mut();
                    browser.watching_archive = None;
                    browser.progress_override = None;
                    changed = true;
                }
            }
        }
    }

    while let Ok((id, content)) = app.preview_rx.try_recv() {
        let Some(preview) = app.preview_panel_mut() else {
            continue;
        };
        if id != preview.request_id {
            continue;
        }
        match content {
            core::PreviewContent::TextChunk { text, .. } => match preview.content {
                Some(core::PreviewContent::Text(ref mut existing)) => {
                    existing.push_str(&text);
                }
                _ => preview.content = Some(core::PreviewContent::Text(text)),
            },
            core::PreviewContent::BinaryChunk { data, .. } => match preview.content {
                Some(core::PreviewContent::Binary(ref mut existing)) => {
                    existing.extend_from_slice(&data);
                }
                _ => preview.content = Some(core::PreviewContent::Binary(data)),
            },
            other => preview.content = Some(other),
        }
        preview.loading_since = None;
        changed = true;
    }
    if let Some(preview) = app.preview_panel()
        && let Some(started) = preview.loading_since
        && started.elapsed() > std::time::Duration::from_millis(300)
    {
        changed = true;
    }

    while let Ok((epoch, notes)) = app.dir_size_rx.try_recv() {
        if apply_dir_size_notes(app, epoch, notes) {
            changed = true;
        }
    }
    while let Ok((host, path, size)) = app.remote_dir_size_rx.try_recv() {
        let key = (host.clone(), path.clone());
        app.remote_dir_size_pending.remove(&key);
        app.remote_dir_sizes.insert(key, size);
        for side in [core::ActivePanel::Left, core::ActivePanel::Right] {
            let panel = app.panel_mut(side);
            let browser = panel.browser_mut();
            let mut updated = false;
            for entry in &mut browser.entries {
                if entry.is_dir
                    && let core::EntryLocation::Remote {
                        host: ref h,
                        path: ref p,
                    } = entry.location
                    && *h == host
                    && *p == path
                {
                    entry.size = Some(size);
                    updated = true;
                }
            }
            if updated && browser.sort_mode == core::SortMode::Size {
                resort_browser_entries(browser);
            }
        }
        changed = true;
    }

    // Poll SFTP connect result
    if let Some(ref rx) = app.sftp_connect_rx
        && let Ok(result) = rx.try_recv()
    {
        let _host = app.take_connecting().unwrap_or_default();
        app.sftp_connect_rx = None;
        match result {
            Ok(session) => {
                let host_key = session.host.clone();
                let arc_session = Arc::new(std::sync::Mutex::new(session));
                let old = app
                    .sftp_sessions
                    .insert(host_key.clone(), arc_session.clone());
                app.sftp_sessions_shared
                    .lock()
                    .unwrap()
                    .insert(host_key.clone(), arc_session);
                // Drop the old session off the UI thread, as above.
                if let Some(old) = old {
                    std::thread::spawn(move || drop(old));
                }
                if let Some(nav) = app.sftp_pending_nav.take()
                    && nav.host == host_key
                {
                    let app_state::SftpNav {
                        host,
                        path,
                        panel,
                        intent,
                    } = nav;
                    navigate_sftp(app, &host, &path, panel, intent);
                }
                // Start the next queued connection if any
                if let Some(nav) = app.sftp_nav_queue.pop_front() {
                    navigate_sftp(app, &nav.host, &nav.path, nav.panel, nav.intent);
                }
            }
            Err(msg) => {
                let pending = app.sftp_pending_nav.take();
                app.record_error("sftp", msg.clone());
                // The listing was preserved when the session dropped. If this
                // panel is still showing that remote host, the reconnect just
                // failed for real — surface the error in the panel now. A failed
                // fresh connect from a local view only needs the log entry.
                if let Some(nav) = pending {
                    let browser = app.panel_mut(nav.panel).browser_mut();
                    if matches!(
                        &browser.browser_mode,
                        core::BrowserMode::Remote { host, .. } if *host == nav.host
                    ) {
                        apply_dir_batch(browser, core::DirBatch::Error(msg), show_hidden);
                    }
                }
                // Continue with next queued navigation despite error
                if let Some(nav) = app.sftp_nav_queue.pop_front() {
                    navigate_sftp(app, &nav.host, &nav.path, nav.panel, nav.intent);
                }
            }
        }
        changed = true;
    }

    if let Some(rx) = app.ios_open_rx.take() {
        match rx.try_recv() {
            Ok(result) => {
                let panel = app.ios_open_panel.take().unwrap_or(app.active_panel);
                let _ = app.take_opening();
                match result {
                    Ok(path) => load_fs_directory_async(app, path, panel, None),
                    Err(message) => app.record_error("ios", message),
                }
                changed = true;
            }
            Err(mpsc::TryRecvError::Empty) => {
                app.ios_open_rx = Some(rx);
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                app.ios_open_panel = None;
                let _ = app.take_opening();
                changed = true;
            }
        }
    }

    if let Some(rx) = app.sftp_reveal_rx.take() {
        match rx.try_recv() {
            Ok(reveal) => {
                load_sftp_directory_async(
                    app,
                    &reveal.host,
                    &reveal.directory,
                    reveal.panel,
                    reveal.file_name,
                );
                changed = true;
            }
            Err(mpsc::TryRecvError::Empty) => {
                app.sftp_reveal_rx = Some(rx);
            }
            Err(mpsc::TryRecvError::Disconnected) => {}
        }
    }

    while let Ok(result) = app.edit_rx.try_recv() {
        if let Some(edit) = app.edit_panel_mut()
            && result.id == edit.request_id
        {
            edit.load = if result.failed {
                app_state::EditLoad::Failed
            } else {
                app_state::EditLoad::Loaded
            };
            edit.text = result.text;
            edit.crlf = result.crlf;
            edit.highlight_hash = hash_text(&edit.text);
            edit.highlight_wrap_width = 0.0;
            edit.highlight_key = Some(format!("edit:{}", result.path.to_string_lossy()));
            edit.highlight_dirty_at = None;
            edit.dirty = false;
            edit.confirm_discard = false;
            changed = true;
        }
    }

    while let Ok(event) = app.search_rx.try_recv() {
        match event {
            core::SearchEvent::Match { id, result } => {
                if id == app.search_request_id {
                    app.search_results.push(result);
                    let result = app.search_results.last().unwrap().clone();
                    let progress_for_panel = match app.search_status {
                        app_state::SearchStatus::Running(mut progress) => {
                            progress.matched = progress.matched.saturating_add(1);
                            app.search_status = app_state::SearchStatus::Running(progress);
                            Some((progress.matched, None))
                        }
                        app_state::SearchStatus::Done(mut progress) => {
                            progress.matched = progress.matched.saturating_add(1);
                            app.search_status = app_state::SearchStatus::Done(progress);
                            Some((progress.matched, None))
                        }
                        app_state::SearchStatus::Idle => None,
                    };
                    let search_host = app.search_remote_host.clone();
                    let Some(browser) = app.search_target_browser_mut() else {
                        continue;
                    };
                    let app_state::BrowserState {
                        browser_mode: ref mode,
                        ..
                    } = *browser;
                    let display_name = match mode {
                        core::BrowserMode::Search { root, .. } => result
                            .path
                            .strip_prefix(root)
                            .ok()
                            .and_then(|p| p.to_str())
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| {
                                result
                                    .path
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("<unknown>")
                                    .to_string()
                            }),
                        _ => result
                            .path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("<unknown>")
                            .to_string(),
                    };
                    let location = match result.remote_path {
                        Some(ref rp) => core::EntryLocation::Remote {
                            host: search_host.unwrap_or_default(),
                            path: rp.clone(),
                        },
                        None => core::EntryLocation::Fs(result.path.clone()),
                    };
                    if show_hidden || !is_hidden_name(&display_name) {
                        browser.entries.push(core::DirEntry {
                            name: display_name,
                            is_dir: result.is_dir,
                            is_symlink: false,
                            link_target: None,
                            location,
                            size: result.size,
                            modified: result.modified,
                        });
                        resort_browser_entries(browser);
                    }
                    if let Some(progress) = progress_for_panel {
                        browser.progress_override = Some(progress);
                    }
                    changed = true;
                }
            }
            core::SearchEvent::Progress { id, progress } => {
                if id == app.search_request_id {
                    app.search_status = app_state::SearchStatus::Running(progress);
                    if let Some(browser) = app.search_target_browser_mut() {
                        browser.progress_override =
                            Some((progress.matched, Some(progress.scanned)));
                    }
                    changed = true;
                }
            }
            core::SearchEvent::Done { id, progress } => {
                if id == app.search_request_id {
                    app.search_status = app_state::SearchStatus::Done(progress);
                    if let Some(browser) = app.search_target_browser_mut() {
                        browser.progress_override = None;
                    }
                    changed = true;
                }
            }
            core::SearchEvent::Error { id, message } => {
                if id == app.search_request_id {
                    eprintln!("Search error: {message}");
                    app.search_status = app_state::SearchStatus::Done(core::SearchProgress {
                        scanned: 0,
                        matched: 0,
                    });
                    if let Some(browser) = app.search_target_browser_mut() {
                        browser.progress_override = None;
                    }
                    changed = true;
                }
            }
        }
    }

    if sync_auto_sizes(app) {
        changed = true;
    }

    changed
}

fn draw_connecting_modal(ctx: &egui::Context, host: &str) {
    draw_wait_modal(ctx, "Connecting", &format!("Connecting to {host}..."));
}

fn draw_opening_modal(ctx: &egui::Context, label: &str) {
    draw_wait_modal(ctx, "Opening", &format!("Opening {label}..."));
}

fn draw_wait_modal(ctx: &egui::Context, title: &str, message: &str) {
    let screen = ctx.content_rect();
    let overlay_layer = egui::LayerId::new(egui::Order::Middle, "connecting_overlay".into());
    ctx.layer_painter(overlay_layer).rect_filled(
        screen,
        egui::CornerRadius::ZERO,
        egui::Color32::from_black_alpha(160),
    );
    egui::Window::new(title)
        .order(egui::Order::Foreground)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new());
                ui.label(message);
            });
        });
}

fn draw_error_modal(ctx: &egui::Context, message: &str) -> bool {
    let screen = ctx.content_rect();
    let overlay_layer = egui::LayerId::new(egui::Order::Middle, "error_overlay".into());
    ctx.layer_painter(overlay_layer).rect_filled(
        screen,
        egui::CornerRadius::ZERO,
        egui::Color32::from_black_alpha(160),
    );
    let mut closed = false;
    egui::Window::new("Error")
        .order(egui::Order::Foreground)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            ui.add_space(4.0);
            ui.colored_label(egui::Color32::from_rgb(255, 120, 120), message);
            ui.add_space(8.0);
            if ui
                .add(egui::Button::new("OK").min_size(egui::vec2(80.0, 0.0)))
                .clicked()
            {
                closed = true;
            }
        });
    closed
}

fn draw_elevation_modal(ctx: &egui::Context, message: &str) -> Option<bool> {
    let screen = ctx.content_rect();
    let overlay_layer = egui::LayerId::new(egui::Order::Middle, "elevation_overlay".into());
    ctx.layer_painter(overlay_layer).rect_filled(
        screen,
        egui::CornerRadius::ZERO,
        egui::Color32::from_black_alpha(160),
    );
    let mut result = None;
    egui::Window::new("Permission Denied")
        .order(egui::Order::Foreground)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            ui.add_space(4.0);
            ui.colored_label(egui::Color32::from_rgb(255, 120, 120), message);
            ui.add_space(4.0);
            ui.label("An OS authentication prompt will appear.");
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui
                    .add(egui::Button::new("Retry with elevation").min_size(egui::vec2(160.0, 0.0)))
                    .clicked()
                {
                    result = Some(true);
                }
                if ui
                    .add(egui::Button::new("Dismiss").min_size(egui::vec2(80.0, 0.0)))
                    .clicked()
                {
                    result = Some(false);
                }
            });
        });
    result
}

fn draw_async_indicator(ctx: &egui::Context, app: &app_state::AppState) {
    let search_running = matches!(app.search_status, app_state::SearchStatus::Running(_));
    // Largest entry count among archives still being indexed, if any. Gives the
    // user a live "still working" signal — a big remote archive can take a
    // while to stream in, and without this the panel would look frozen/empty.
    let indexing_count = [core::ActivePanel::Left, core::ActivePanel::Right]
        .into_iter()
        .filter_map(|side| {
            let archive = app.panel(side).browser().watching_archive.as_ref()?;
            let shared = app.archive_index.get(archive)?;
            Some(
                shared
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .entries
                    .len(),
            )
        })
        .max();
    let is_busy = app.io_in_flight > 0
        || search_running
        || indexing_count.is_some()
        || !app.dir_size_pending.is_empty()
        || !app.remote_dir_size_pending.is_empty();
    if !is_busy {
        return;
    }
    let t = ctx.input(|i| i.time);
    let spinner = ["|", "/", "-", "\\"][((t * 6.0) as usize) % 4];
    let mut label = spinner.to_string();
    if app.io_in_flight > 0 {
        label += &format!(" {}io", app.io_in_flight);
    }
    if search_running {
        label += " scan";
    }
    if let Some(count) = indexing_count {
        label += &format!(" {count} indexed");
    }
    let sz_pending = app.dir_size_pending.len() + app.remote_dir_size_pending.len();
    if sz_pending > 0 {
        label += &format!(" {sz_pending}sz");
    }
    let colors = app.theme.colors();
    egui::Area::new(egui::Id::new("async_indicator"))
        .anchor(egui::Align2::RIGHT_BOTTOM, egui::Vec2::new(-8.0, -8.0))
        .interactable(false)
        .show(ctx, |ui| {
            ui.label(
                egui::RichText::new(label)
                    .small()
                    .color(color32(colors.row_fg_inactive)),
            );
        });
    ctx.request_repaint_after(std::time::Duration::from_millis(160));
}

fn navigate_quick_jump(
    app: &mut app_state::AppState,
    result: ui::quick_jump::QuickJumpResult,
    target_panel: core::ActivePanel,
) {
    if result.category == app_state::QuickJumpCategory::Ssh {
        let host = result.path.to_string_lossy().to_string();
        app.search_ui = app_state::SearchUiState::Closed;
        navigate_sftp(
            app,
            &host,
            "/",
            target_panel,
            app_state::SftpNavIntent::Directory,
        );
        return;
    }
    if result.category == app_state::QuickJumpCategory::Ios {
        open_ios_place(app, &result, target_panel);
        return;
    }
    if result.category == app_state::QuickJumpCategory::Remote {
        let host = match result.host {
            Some(host) => host,
            None => {
                let browser = app.panel(target_panel).browser();
                match browser.browser_mode {
                    core::BrowserMode::Remote { ref host, .. } => host.clone(),
                    _ => return,
                }
            }
        };
        let remote_path = result.path.to_string_lossy().to_string();
        app.search_ui = app_state::SearchUiState::Closed;
        navigate_sftp(
            app,
            &host,
            &remote_path,
            target_panel,
            app_state::SftpNavIntent::RevealFile,
        );
        return;
    }
    if let Some((dir, name)) = local_goto_target(&result.path) {
        app.search_ui = app_state::SearchUiState::Closed;
        load_fs_directory_async(app, dir, target_panel, name);
    }
}

/// A directory opens itself. A file (or a symlink to one) opens its folder
/// with that name selected. A path that does not exist is left alone.
fn local_goto_target(path: &Path) -> Option<(PathBuf, Option<String>)> {
    if path.is_dir() {
        return Some((path.to_path_buf(), None));
    }
    if path.symlink_metadata().is_err() {
        return None;
    }
    let name = path.file_name()?.to_string_lossy().into_owned();
    if name.is_empty() {
        return None;
    }
    let parent = path.parent()?;
    let parent = if parent.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        parent.to_path_buf()
    };
    parent.is_dir().then_some((parent, Some(name)))
}

/// Parent directory and final component of a remote file path.
fn remote_file_location(path: &str) -> Option<(String, String)> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "/" {
        return None;
    }
    let name = trimmed.rsplit('/').next()?;
    if name.is_empty() {
        return None;
    }
    Some((remote_parent(trimmed), name.to_string()))
}

enum RemotePathKind {
    Directory,
    File,
}

/// `None` means the stat failed or omitted a file type, so the path is listed
/// as given and a failure stays visible. Only a confirmed file opens its folder.
fn sftp_reveal_target(path: &str, kind: Option<RemotePathKind>) -> (String, Option<String>) {
    if let Some(RemotePathKind::File) = kind
        && let Some((dir, name)) = remote_file_location(path)
    {
        return (dir, Some(name));
    }
    (path.to_string(), None)
}

/// Select `prefer_name` when it is already on screen. Otherwise keep it for
/// the listing that is about to arrive. An unchanged refresh skips that
/// listing, so a hit here must not stay pending or the cursor jumps back later.
fn assign_prefer_name(browser: &mut app_state::BrowserState, prefer_name: Option<String>) {
    if let Some(ref name) = prefer_name
        && let Some(idx) = browser.entries.iter().position(|entry| entry.name == *name)
    {
        browser.selected_index = idx;
        browser.top_index = idx.saturating_sub(5);
        browser.prefer_select_name = None;
        return;
    }
    browser.prefer_select_name = prefer_name;
}

fn open_ios_place(
    app: &mut app_state::AppState,
    result: &ui::quick_jump::QuickJumpResult,
    target_panel: core::ActivePanel,
) {
    let Some(ios) = result.ios.clone() else {
        return;
    };
    app.search_ui = app_state::SearchUiState::Closed;
    if fileman::ios::is_openable(&result.path) {
        load_fs_directory_async(app, result.path.clone(), target_panel, None);
        return;
    }
    let udid = ios.udid.clone();
    let (tx, rx) = mpsc::channel();
    let wake = app.wake.clone();
    thread::spawn(move || {
        let mounted = fileman::ios::mount(&udid);
        let _ = tx.send(mounted);
        if let Some(ref wake) = wake {
            wake();
        }
    });
    app.ios_open_rx = Some(rx);
    app.ios_open_panel = Some(target_panel);
    app.open_modal(app_state::Modal::Opening(ios.label));
}

fn navigate_sftp(
    app: &mut app_state::AppState,
    host: &str,
    remote_path: &str,
    target_panel: core::ActivePanel,
    intent: app_state::SftpNavIntent,
) {
    if host.is_empty() {
        return;
    }
    // A directory connect must not lose to a file stat still in flight.
    // RevealFile replaces this receiver below.
    app.sftp_reveal_rx = None;
    // Already connected — load directory directly
    if app.sftp_sessions.contains_key(host) {
        match intent {
            app_state::SftpNavIntent::Directory => {
                load_sftp_directory_async(app, host, remote_path, target_panel, None);
            }
            app_state::SftpNavIntent::RevealFile => {
                reveal_sftp_file(app, host, remote_path, target_panel);
            }
        }
        return;
    }
    let nav = app_state::SftpNav {
        host: host.to_string(),
        path: remote_path.to_string(),
        panel: target_panel,
        intent,
    };
    // If another connection is already in progress, queue this one
    if app.sftp_connecting().is_some() {
        app.sftp_nav_queue.push_back(nav);
        return;
    }
    // Spawn SFTP connection in a background thread
    let host_owned = host.to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    let wake = app.wake.clone();
    std::thread::spawn(move || {
        let result = fileman::sftp::connect(&host_owned);
        let _ = tx.send(result);
        if let Some(ref wake) = wake {
            wake();
        }
    });
    app.open_modal(app_state::Modal::Connecting(host.to_string()));
    app.sftp_connect_rx = Some(rx);
    app.sftp_pending_nav = Some(nav);
}

/// Stat `remote_path` off the UI thread. A file opens its folder with that
/// file selected; a directory is listed as itself.
fn reveal_sftp_file(
    app: &mut app_state::AppState,
    host: &str,
    remote_path: &str,
    panel: core::ActivePanel,
) {
    let Some(session) = app.sftp_sessions.get(host).map(Arc::clone) else {
        return;
    };
    let requested = remote_path.to_string();
    let host_owned = host.to_string();
    let (tx, rx) = mpsc::channel();
    let wake = app.wake.clone();
    thread::spawn(move || {
        let locked = session.lock().unwrap_or_else(|poison| poison.into_inner());
        let path = fileman::sftp::canonicalize_remote_path(&requested, locked.home_dir.as_deref());
        let kind = match locked.sftp.stat(&path) {
            Ok(attrs) if attrs.is_dir() => Some(RemotePathKind::Directory),
            Ok(attrs) if attrs.permissions.is_some() => Some(RemotePathKind::File),
            _ => None,
        };
        drop(locked);
        let (directory, file_name) = sftp_reveal_target(&path, kind);
        let _ = tx.send(app_state::SftpReveal {
            host: host_owned,
            panel,
            directory,
            file_name,
        });
        if let Some(ref wake) = wake {
            wake();
        }
    });
    app.sftp_reveal_rx = Some(rx);
}

fn load_sftp_directory_async(
    app: &mut app_state::AppState,
    host: &str,
    remote_path: &str,
    target_panel: core::ActivePanel,
    prefer_name: Option<String>,
) {
    // A newer listing wins over a Go To stat that has not finished yet.
    app.sftp_reveal_rx = None;
    let session = match app.sftp_sessions.get(host) {
        Some(s) => Arc::clone(s),
        None => {
            navigate_sftp(
                app,
                host,
                remote_path,
                target_panel,
                app_state::SftpNavIntent::Directory,
            );
            return;
        }
    };
    let home = session
        .try_lock()
        .ok()
        .and_then(|session| session.home_dir.clone());
    let remote_path = fileman::sftp::canonicalize_remote_path(remote_path, home.as_deref());
    let remote_path = remote_path.as_str();

    // Use the synthetic path for stack comparisons.
    let synthetic = PathBuf::from(format!("/sftp/{host}{remote_path}"));
    let auto_refresh = app.settings.auto_refresh;
    let wake_for_refresh = app.wake.clone();
    {
        let browser = app.panel_mut(target_panel).browser_mut();
        let same_dir = browser.current_path == synthetic;
        if !same_dir {
            let is_child =
                synthetic.starts_with(&browser.current_path) && synthetic != browser.current_path;
            if is_child {
                // Descending: push current directory (with entries_rx) onto stack.
                let dir_mtime = captured_dir_mtime(browser);
                let cache = app_state::DirListingCache {
                    current_path: browser.current_path.clone(),
                    entries: std::mem::take(&mut browser.entries),
                    selected_index: browser.selected_index,
                    top_index: browser.top_index,
                    load: std::mem::take(&mut browser.load),
                    sort_mode: browser.sort_mode,
                    sort_desc: browser.sort_desc,
                    dir_mtime,
                };
                browser.parent_cache.push(cache);
            } else {
                // Ascending or lateral: pop until match or exhaust.
                let mut restored = None;
                while let Some(top) = browser.parent_cache.last() {
                    if top.current_path == synthetic {
                        restored = browser.parent_cache.pop();
                        break;
                    } else {
                        browser.parent_cache.pop();
                    }
                }
                if let Some(cached) = restored {
                    let sort_mode = browser.sort_mode;
                    let sort_desc = browser.sort_desc;
                    browser.browser_mode = core::BrowserMode::Remote {
                        host: host.to_string(),
                        path: remote_path.to_string(),
                    };
                    browser.current_path = synthetic;
                    browser.entries = cached.entries;
                    browser.selected_index = 0;
                    browser.top_index = 0;
                    browser.dir_token = browser.dir_token.wrapping_add(1);
                    browser.container_root = None;
                    browser.watching_archive = None;
                    browser.progress_override = None;
                    browser.marked.clear();
                    browser.listing_mtime = cached.dir_mtime;
                    sort_entries(&mut browser.entries, sort_mode, sort_desc);
                    if let Some(ref name) = prefer_name
                        && let Some(idx) = browser.entries.iter().position(|e| e.name == *name)
                    {
                        browser.selected_index = idx;
                        browser.top_index = idx.saturating_sub(5);
                    }
                    browser.prefer_select_name = prefer_name;

                    // Auto-freshness: kick off a background refresh so the
                    // restored cache is replaced with current data the moment
                    // the remote stat-and-readdir finishes. The cached entries
                    // stay visible until first DirBatch::Replace arrives;
                    // dir_token tagging guarantees stale batches from any
                    // earlier in-flight load (cached.load was discarded just
                    // above) cannot resurface. Gated on settings.auto_refresh.
                    if auto_refresh {
                        let (tx, rx) = mpsc::channel::<core::DirBatch>();
                        browser.load = app_state::LoadState::start(rx, browser.dir_token);
                        spawn_sftp_load_thread(
                            Arc::clone(&session),
                            host.to_string(),
                            remote_path.to_string(),
                            tx,
                            wake_for_refresh,
                            true, // atomic — buffer + single Replace at end
                        );
                    }
                    return;
                }
            }
        }
    }

    let host_owned = host.to_string();
    let path_owned = remote_path.to_string();

    let (tx, rx) = mpsc::channel::<core::DirBatch>();
    let wake = app.wake.clone();

    let panel = app.panel_mut(target_panel);
    let browser = panel.browser_mut();
    let same_dir = browser.current_path == synthetic;
    browser.browser_mode = core::BrowserMode::Remote {
        host: host.to_string(),
        path: remote_path.to_string(),
    };
    browser.current_path = synthetic.clone();
    // On a same-directory reload keep the current listing on screen and refresh
    // it in place; only blank to a "Loading..." placeholder when moving into a
    // different directory, where there's nothing worth keeping.
    if !same_dir {
        browser.entries.clear();
        browser.entries.push(core::DirEntry {
            name: "Loading...".to_string(),
            is_dir: false,
            is_symlink: false,
            link_target: None,
            location: core::EntryLocation::Remote {
                host: host.to_string(),
                path: remote_path.to_string(),
            },
            size: None,
            modified: None,
        });
        browser.selected_index = 0;
        browser.top_index = 0;
        browser.listing_mtime = None;
        browser.folder_narrow = None;
    } else {
        let _ = lift_folder_narrow(browser);
    }
    browser.dir_token = browser.dir_token.wrapping_add(1);
    browser.load = app_state::LoadState::start(rx, browser.dir_token);
    assign_prefer_name(browser, prefer_name);
    browser.container_root = None;
    browser.watching_archive = None;
    browser.progress_override = None;

    // Stream for snappy first-paint when entering a new directory; on a same-dir
    // reload buffer atomically so entries swap in one shot (apply_dir_batch
    // skips the swap entirely when the listing is unchanged).
    spawn_sftp_load_thread(session, host_owned, path_owned, tx, wake, same_dir);
}

/// Spawn the SFTP directory-streaming loader thread. Shared between the
/// fresh-load and cache-restore-with-background-refresh paths.
///
/// When `atomic` is true (cache-refresh case), the loader buffers every
/// entry in memory and emits a single `Replace` at completion — the user
/// sees one swap, not the streaming `Replace(first 64) + Append + ...`
/// sequence that would otherwise flash partial contents on top of the
/// already-shown cache. When `atomic` is false (initial fresh load), it
/// streams as before for snappy first-paint.
fn spawn_sftp_load_thread(
    session: Arc<std::sync::Mutex<fileman::sftp::SftpSession>>,
    host: String,
    path: String,
    tx: mpsc::Sender<core::DirBatch>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
    atomic: bool,
) {
    navigato_support::feature(navigato_support::Feature::Remote);
    thread::spawn(move || {
        let _directory = navigato_support::timer(navigato_support::Metric::DirectoryRemote);
        let locked = session.lock().unwrap_or_else(|p| p.into_inner());
        let stat_path = if path.is_empty() { "/" } else { path.as_str() };
        if let Some(secs) = locked
            .sftp
            .stat(stat_path)
            .ok()
            .and_then(|attrs| attrs.mtime)
        {
            let _ = tx.send(core::DirBatch::DirectoryModified(unix_secs_to_system_time(
                u64::from(secs),
            )));
            if let Some(ref wake) = wake {
                wake();
            }
        }
        let mut buffered: Vec<core::DirEntry> = Vec::new();
        let mut first = true;
        let result = fileman::sftp::read_directory_streaming(&locked.sftp, &host, &path, |batch| {
            if atomic {
                buffered.extend(batch);
                return;
            }
            let msg = if first {
                first = false;
                core::DirBatch::Replace(batch)
            } else {
                core::DirBatch::Append(batch)
            };
            let _ = tx.send(msg);
            if let Some(ref wake) = wake {
                wake();
            }
        });
        if let Err((msg, is_connection_error)) = result {
            let batch = if is_connection_error {
                core::DirBatch::ConnectionError(msg)
            } else {
                core::DirBatch::Error(msg)
            };
            let _ = tx.send(batch);
        } else if atomic {
            let _ = tx.send(core::DirBatch::Replace(buffered));
        }
        if let Some(ref wake) = wake {
            wake();
        }
    });
}

fn load_fs_directory_async(
    app: &mut app_state::AppState,
    path: PathBuf,
    target_panel: core::ActivePanel,
    prefer_name: Option<String>,
) {
    app.sftp_reveal_rx = None;
    let same_dir = app.panel(target_panel).browser().current_path == path;
    let mut initial: Vec<core::DirEntry> = Vec::new();
    let mut has_parent_entry = false;
    if path.parent().is_some() {
        initial.push(core::DirEntry {
            name: "..".to_string(),
            is_dir: true,
            is_symlink: false,
            link_target: None,
            location: core::EntryLocation::Fs(path.parent().unwrap().to_path_buf()),
            size: None,
            modified: None,
        });
        has_parent_entry = true;
    }

    app.stash_container_cache(target_panel);

    // Try to restore from the parent cache stack.
    if !same_dir {
        let browser = app.panel_mut(target_panel).browser_mut();
        let is_child = path.starts_with(&browser.current_path) && path != browser.current_path;
        if is_child {
            // Descending: push the current directory onto the parent stack
            // (with its entries_rx so async loading keeps going).
            let dir_mtime = captured_dir_mtime(browser);
            let cache = app_state::DirListingCache {
                current_path: browser.current_path.clone(),
                entries: std::mem::take(&mut browser.entries),
                selected_index: browser.selected_index,
                top_index: browser.top_index,
                load: std::mem::take(&mut browser.load),
                sort_mode: browser.sort_mode,
                sort_desc: browser.sort_desc,
                dir_mtime,
            };
            browser.parent_cache.push(cache);
        } else {
            // Ascending or lateral: pop until we find the target or exhaust the stack.
            let mut restored = None;
            while let Some(top) = browser.parent_cache.last() {
                if top.current_path == path {
                    restored = browser.parent_cache.pop();
                    break;
                } else {
                    browser.parent_cache.pop(); // discard non-ancestor
                }
            }
            if let Some(cached) = restored {
                // Check if the directory has been modified since we cached it.
                let current_mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
                let stale = match (cached.dir_mtime, current_mtime) {
                    (Some(old), Some(now)) => now > old,
                    _ => false, // can't tell — trust the cache
                };
                if !stale {
                    // Restore from cache — entries may have grown via background loading.
                    let sort_mode = browser.sort_mode;
                    let sort_desc = browser.sort_desc;
                    browser.current_path = path;
                    browser.browser_mode = core::BrowserMode::Fs;
                    browser.entries = cached.entries;
                    browser.selected_index = 0;
                    browser.top_index = 0;
                    browser.inline_rename = None;
                    browser.dir_token = browser.dir_token.wrapping_add(1);
                    browser.load = cached.load;
                    browser.load.retag(browser.dir_token);
                    browser.watching_archive = None;
                    browser.index_last_seen = 0;
                    browser.progress_override = None;
                    browser.marked.clear();
                    browser.listing_mtime = cached.dir_mtime;
                    // Re-sort since batches accumulated without sorting.
                    sort_entries(&mut browser.entries, sort_mode, sort_desc);
                    if let Some(ref name) = prefer_name
                        && let Some(idx) = browser.entries.iter().position(|e| e.name == *name)
                    {
                        browser.selected_index = idx;
                        browser.top_index = idx.saturating_sub(5);
                    }
                    browser.prefer_select_name = prefer_name;
                    return;
                }
                // Cache is stale — fall through to fresh load.
            }
            // Stack exhausted with no match — fall through to fresh load.
        }
    }

    let (tx, rx) = mpsc::channel::<core::DirBatch>();
    let path_clone = path.clone();
    let wake = app.wake.clone();
    let dir_sizes_snapshot = app.dir_sizes.clone();
    let dir_sizes_fallback = app.dir_sizes.clone();

    if let Ok(mut rd) = fs::read_dir(&path) {
        let mut snapshot: Vec<core::DirEntry> = Vec::with_capacity(128);
        for _ in 0..128 {
            match rd.next() {
                Some(Ok(entry)) => {
                    let file_name = entry.file_name().to_string_lossy().to_string();
                    let ft = entry.file_type().ok();
                    let is_symlink = ft.as_ref().map(|f| f.is_symlink()).unwrap_or(false);
                    let metadata = if is_symlink {
                        fs::metadata(entry.path()).ok()
                    } else {
                        entry.metadata().ok()
                    };
                    let is_dir = if is_symlink {
                        metadata.as_ref().map(|m| m.is_dir()).unwrap_or(false)
                    } else {
                        ft.map(|f| f.is_dir()).unwrap_or(false)
                    };
                    let size = if is_dir {
                        dir_sizes_snapshot.get(&entry.path()).copied()
                    } else {
                        metadata.as_ref().map(|m| m.len())
                    };
                    let modified = metadata
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs());
                    let link_target = if is_symlink {
                        fs::read_link(entry.path())
                            .ok()
                            .map(|t| t.to_string_lossy().into_owned())
                    } else {
                        None
                    };
                    snapshot.push(core::DirEntry {
                        name: file_name,
                        is_dir,
                        is_symlink,
                        link_target,
                        location: core::EntryLocation::Fs(entry.path()),
                        size,
                        modified,
                    });
                }
                Some(Err(_)) | None => break,
            }
        }
        // For same-dir reloads, skip the initial Append to avoid transient
        // duplicates (old entries + appended snapshot) that corrupt ScrollArea state.
        if !snapshot.is_empty() && !same_dir {
            let _ = tx.send(core::DirBatch::Append(snapshot.clone()));
        }
        thread::spawn(move || {
            let _directory = navigato_support::timer(navigato_support::Metric::DirectoryLocal);
            let chunk = 500usize;
            let mut all: Vec<core::DirEntry> = snapshot;
            for entry in rd.flatten() {
                let file_name = entry.file_name().to_string_lossy().to_string();
                if let Ok(file_type) = entry.file_type() {
                    let is_symlink = file_type.is_symlink();
                    let metadata = if is_symlink {
                        fs::metadata(entry.path()).ok()
                    } else {
                        entry.metadata().ok()
                    };
                    let is_dir = if is_symlink {
                        metadata.as_ref().map(|m| m.is_dir()).unwrap_or(false)
                    } else {
                        file_type.is_dir()
                    };
                    let size = if is_dir {
                        dir_sizes_snapshot.get(&entry.path()).copied()
                    } else {
                        metadata.as_ref().map(|m| m.len())
                    };
                    let modified = metadata
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs());
                    let link_target = if is_symlink {
                        fs::read_link(entry.path())
                            .ok()
                            .map(|t| t.to_string_lossy().into_owned())
                    } else {
                        None
                    };
                    all.push(core::DirEntry {
                        name: file_name,
                        is_dir,
                        is_symlink,
                        link_target,
                        location: core::EntryLocation::Fs(entry.path()),
                        size,
                        modified,
                    });
                }
            }
            let mut sorted: Vec<core::DirEntry> = Vec::new();
            if let Some(parent) = path_clone.parent() {
                sorted.push(core::DirEntry {
                    name: "..".to_string(),
                    is_dir: true,
                    is_symlink: false,
                    link_target: None,
                    location: core::EntryLocation::Fs(parent.to_path_buf()),
                    size: None,
                    modified: None,
                });
            }
            sorted.extend(all);

            if sorted.is_empty() {
                return;
            }
            let mut start = 0usize;
            while start < sorted.len() {
                let end = (start + chunk).min(sorted.len());
                let batch = sorted[start..end].to_vec();
                if start == 0 {
                    let _ = tx.send(core::DirBatch::Replace(batch));
                } else {
                    let _ = tx.send(core::DirBatch::Append(batch));
                }
                start = end;
            }
        });
    } else {
        thread::spawn(move || {
            let _directory = navigato_support::timer(navigato_support::Metric::DirectoryLocal);
            let chunk = 500usize;
            let mut all: Vec<core::DirEntry> = Vec::new();
            match fs::read_dir(&path_clone) {
                Err(e) => {
                    let _ = tx.send(core::DirBatch::Error(format!("Cannot read directory: {e}")));
                    if let Some(ref wake) = wake {
                        wake();
                    }
                    return;
                }
                Ok(read_dir) => {
                    for entry in read_dir.flatten() {
                        let file_name = entry.file_name().to_string_lossy().to_string();
                        if let Ok(file_type) = entry.file_type() {
                            let is_symlink = file_type.is_symlink();
                            let metadata = if is_symlink {
                                fs::metadata(entry.path()).ok()
                            } else {
                                entry.metadata().ok()
                            };
                            let is_dir = if is_symlink {
                                metadata.as_ref().map(|m| m.is_dir()).unwrap_or(false)
                            } else {
                                file_type.is_dir()
                            };
                            let size = if is_dir {
                                dir_sizes_fallback.get(&entry.path()).copied()
                            } else {
                                metadata.as_ref().map(|m| m.len())
                            };
                            let modified = metadata
                                .and_then(|m| m.modified().ok())
                                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                                .map(|d| d.as_secs());
                            let link_target = if is_symlink {
                                fs::read_link(entry.path())
                                    .ok()
                                    .map(|t| t.to_string_lossy().into_owned())
                            } else {
                                None
                            };
                            all.push(core::DirEntry {
                                name: file_name,
                                is_dir,
                                is_symlink,
                                link_target,
                                location: core::EntryLocation::Fs(entry.path()),
                                size,
                                modified,
                            });
                        }
                    }
                }
            }
            let mut sorted: Vec<core::DirEntry> = Vec::new();
            if let Some(parent) = path_clone.parent() {
                sorted.push(core::DirEntry {
                    name: "..".to_string(),
                    is_dir: true,
                    is_symlink: false,
                    link_target: None,
                    location: core::EntryLocation::Fs(parent.to_path_buf()),
                    size: None,
                    modified: None,
                });
            }
            sorted.extend(all);
            if sorted.is_empty() {
                return;
            }
            let mut start = 0usize;
            while start < sorted.len() {
                let end = (start + chunk).min(sorted.len());
                let batch = sorted[start..end].to_vec();
                if start == 0 {
                    let _ = tx.send(core::DirBatch::Replace(batch));
                } else {
                    let _ = tx.send(core::DirBatch::Append(batch));
                }
                if let Some(ref wake) = wake {
                    wake();
                }
                start = end;
            }
        });
    }

    let panel_state = app.panel_mut(target_panel);
    let browser = panel_state.browser_mut();
    let initial_loading = initial.is_empty() || has_parent_entry;
    if !same_dir {
        browser.marked.clear();
        browser.top_index = 0;
        browser.entries = initial;
        browser.selected_index = 0;
        browser.folder_narrow = None;
    } else {
        let _ = lift_folder_narrow(browser);
    }
    browser.current_path = path.clone();
    browser.browser_mode = core::BrowserMode::Fs;
    browser.inline_rename = None;
    browser.dir_token = browser.dir_token.wrapping_add(1);
    browser.load = if initial_loading {
        app_state::LoadState::start(rx, browser.dir_token)
    } else {
        // Receiver is short-lived and immediately disconnected — discard.
        drop(rx);
        app_state::LoadState::Idle
    };
    assign_prefer_name(browser, prefer_name);
    browser.watching_archive = None;
    browser.index_last_seen = 0;
    browser.progress_override = None;
    browser.listing_mtime = fs::metadata(&path).and_then(|meta| meta.modified()).ok();
}

fn build_listing_from_index(
    index: &app_state::ArchiveFullIndex,
    archive_path: &Path,
    kind: core::ContainerKind,
    cwd: &str,
) -> Vec<core::DirEntry> {
    let root = index.root.as_deref();
    let mut prefix = String::new();
    if let Some(r) = root {
        prefix.push_str(r.trim_end_matches('/'));
        prefix.push('/');
    }
    if !cwd.is_empty() {
        prefix.push_str(cwd.trim_end_matches('/'));
        prefix.push('/');
    }

    let mut seen_dirs: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut dir_list: Vec<String> = Vec::new();
    let mut file_list: Vec<(String, Option<u64>)> = Vec::new();
    let mut seen_files: std::collections::HashSet<String> = std::collections::HashSet::new();

    for (name, is_dir, size) in &index.entries {
        if !name.starts_with(&prefix) {
            continue;
        }
        let rem = &name[prefix.len()..];
        if rem.is_empty() {
            continue;
        }
        if let Some(slash) = rem.find('/') {
            let dir = &rem[..slash];
            if seen_dirs.insert(dir.to_string()) {
                dir_list.push(dir.to_string());
            }
        } else if *is_dir {
            if seen_dirs.insert(rem.to_string()) {
                dir_list.push(rem.to_string());
            }
        } else if !seen_dirs.contains(rem) && seen_files.insert(rem.to_string()) {
            file_list.push((rem.to_string(), *size));
        }
    }

    let mut entries = Vec::new();

    // ".." entry
    if !cwd.is_empty() {
        let mut parent = cwd
            .trim_end_matches('/')
            .rsplit_once('/')
            .map(|(p, _)| p.to_string())
            .unwrap_or_default();
        if let Some(r) = root
            && parent == *r
        {
            parent.clear();
        }
        entries.push(core::DirEntry {
            name: "..".into(),
            is_dir: true,
            is_symlink: false,
            link_target: None,
            location: core::EntryLocation::Container {
                kind,
                archive_path: archive_path.to_path_buf(),
                inner_path: parent,
            },
            size: None,
            modified: None,
        });
    } else if let Some((host, remote_path)) = fileman::sftp::decode_archive_path(archive_path) {
        let parent_dir = remote_path
            .trim_end_matches('/')
            .rsplit_once('/')
            .map(|(p, _)| p.to_string())
            .unwrap_or_else(|| "/".to_string());
        entries.push(core::DirEntry {
            name: "..".into(),
            is_dir: true,
            is_symlink: false,
            link_target: None,
            location: core::EntryLocation::Remote {
                host,
                path: parent_dir,
            },
            size: None,
            modified: None,
        });
    } else {
        let parent = archive_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        entries.push(core::DirEntry {
            name: "..".into(),
            is_dir: true,
            is_symlink: false,
            link_target: None,
            location: core::EntryLocation::Fs(parent),
            size: None,
            modified: None,
        });
    }

    for d in dir_list {
        let inner = if let Some(r) = root {
            if cwd.is_empty() {
                format!("{}/{}", r.trim_end_matches('/'), d)
            } else {
                format!(
                    "{}/{}/{}",
                    r.trim_end_matches('/'),
                    cwd.trim_end_matches('/'),
                    d
                )
            }
        } else if cwd.is_empty() {
            d.clone()
        } else {
            format!("{}/{}", cwd.trim_end_matches('/'), d)
        };
        entries.push(core::DirEntry {
            name: d,
            is_dir: true,
            is_symlink: false,
            link_target: None,
            location: core::EntryLocation::Container {
                kind,
                archive_path: archive_path.to_path_buf(),
                inner_path: inner,
            },
            size: None,
            modified: None,
        });
    }

    for (f, size) in file_list {
        let inner = if let Some(r) = root {
            if cwd.is_empty() {
                format!("{}/{}", r.trim_end_matches('/'), f)
            } else {
                format!(
                    "{}/{}/{}",
                    r.trim_end_matches('/'),
                    cwd.trim_end_matches('/'),
                    f
                )
            }
        } else if cwd.is_empty() {
            f.clone()
        } else {
            format!("{}/{}", cwd.trim_end_matches('/'), f)
        };
        entries.push(core::DirEntry {
            name: f,
            is_dir: false,
            is_symlink: false,
            link_target: None,
            location: core::EntryLocation::Container {
                kind,
                archive_path: archive_path.to_path_buf(),
                inner_path: inner,
            },
            size,
            modified: None,
        });
    }

    entries
}

/// Mtime to store on a parent-cache entry. Local directories are re-stat'd.
/// Remote listings keep the stamp from the SFTP stat; the synthetic `/sftp/...`
/// path is not a local directory.
fn captured_dir_mtime(browser: &app_state::BrowserState) -> Option<SystemTime> {
    match browser.browser_mode {
        core::BrowserMode::Fs => fs::metadata(&browser.current_path)
            .and_then(|meta| meta.modified())
            .ok(),
        _ => browser.listing_mtime,
    }
}

pub(crate) fn unix_secs_to_system_time(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}

/// Stamp for an archive listing. Local files are stat'd here. Remote archives
/// carry the mtime from the directory entry that opened them, or the stamp
/// already stored while browsing inside the same archive.
fn container_fresh_mtime(
    app: &app_state::AppState,
    panel: core::ActivePanel,
    archive_path: &Path,
    known_mtime: Option<SystemTime>,
) -> Option<SystemTime> {
    if fileman::sftp::decode_archive_path(archive_path).is_some() {
        let browser = app.panel(panel).browser();
        let carried = match browser.browser_mode {
            core::BrowserMode::Container {
                archive_path: ref previous,
                ..
            } if previous == archive_path => browser.listing_mtime,
            _ => None,
        };
        known_mtime.or(carried)
    } else {
        fs::metadata(archive_path)
            .and_then(|meta| meta.modified())
            .ok()
    }
}

fn load_container_directory_async(
    app: &mut app_state::AppState,
    kind: core::ContainerKind,
    archive_path: PathBuf,
    cwd: String,
    root_hint: Option<String>,
    target_panel: core::ActivePanel,
    prefer_name: Option<String>,
    cache_mode: ContainerLoadMode,
    return_remote: Option<(String, String)>,
    known_mtime: Option<SystemTime>,
) {
    navigato_support::feature(navigato_support::Feature::Archive);
    app.stash_container_cache(target_panel);
    let fresh_mtime = container_fresh_mtime(app, target_panel, &archive_path, known_mtime);
    let stored_mtime = app.archive_index.get(&archive_path).and_then(|shared| {
        shared
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .archive_mtime
    });
    let mut cache_mode = cache_mode;
    if cache_mode == ContainerLoadMode::UseCache
        && matches!(
            (stored_mtime, fresh_mtime),
            (Some(old), Some(now)) if now > old
        )
    {
        cache_mode = ContainerLoadMode::ForceReload;
    }
    let cache_key = (archive_path.clone(), cwd.clone(), kind);
    let mut cached = app.container_dir_cache.remove(&cache_key);
    if cache_mode == ContainerLoadMode::ForceReload {
        cached = None;
        app.archive_index.remove(&archive_path);
        app.container_dir_cache
            .retain(|key, _| key.0 != archive_path);
    }
    let mut root_hint = root_hint.or_else(|| cached.as_ref().and_then(|cache| cache.root.clone()));
    let mut initial: Vec<core::DirEntry> = if let Some(ref cache) = cached {
        cache.entries.clone()
    } else {
        Vec::new()
    };
    if initial.is_empty() {
        if !cwd.is_empty() {
            let mut parent = cwd
                .trim_end_matches('/')
                .rsplit_once('/')
                .map(|(p, _)| p.to_string())
                .unwrap_or_default();
            if let Some(ref root) = root_hint
                && parent == *root
            {
                parent.clear();
            }
            initial.push(core::DirEntry {
                name: "..".into(),
                is_dir: true,
                is_symlink: false,
                link_target: None,
                location: core::EntryLocation::Container {
                    kind,
                    archive_path: archive_path.clone(),
                    inner_path: parent,
                },
                size: None,
                modified: None,
            });
        } else if let Some((host, remote_path)) = return_remote.clone().or_else(|| {
            fileman::sftp::decode_archive_path(&archive_path).map(|(h, p)| {
                let parent = p
                    .trim_end_matches('/')
                    .rsplit_once('/')
                    .map(|(parent, _)| parent.to_string())
                    .unwrap_or_else(|| "/".to_string());
                (h, parent)
            })
        }) {
            initial.push(core::DirEntry {
                name: "..".into(),
                is_dir: true,
                is_symlink: false,
                link_target: None,
                location: core::EntryLocation::Remote {
                    host,
                    path: remote_path,
                },
                size: None,
                modified: None,
            });
        } else {
            let parent = archive_path
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."))
                .to_path_buf();
            initial.push(core::DirEntry {
                name: "..".into(),
                is_dir: true,
                is_symlink: false,
                link_target: None,
                location: core::EntryLocation::Fs(parent),
                size: None,
                modified: None,
            });
        }
    }

    let resume_load = cached.as_mut().map(|cache| std::mem::take(&mut cache.load));
    let skip_loading = resume_load.is_some();
    let wake = app.wake.clone();

    // Check if a shared index already exists (even incomplete)
    let mut used_index = false;
    let mut watching = false;
    if !skip_loading && let Some(shared) = app.archive_index.get(&archive_path).cloned() {
        let idx = shared.lock().unwrap_or_else(|p| p.into_inner());
        // If the previous load failed (e.g. permission denied), drop the
        // cached empty index so we re-attempt reading rather than serve
        // stale nothing.
        if idx.failed {
            drop(idx);
            app.archive_index.remove(&archive_path);
        } else {
            let mut listing = build_listing_from_index(&idx, &archive_path, kind, &cwd);
            let browser = app.panel(target_panel).browser();
            sort_entries(&mut listing, browser.sort_mode, browser.sort_desc);
            root_hint = idx.root.clone();
            let entry_count = idx.entries.len();
            let complete = idx.complete;
            drop(idx);
            initial = listing;
            used_index = true;
            if !complete {
                watching = true;
            }
            let _ = entry_count; // used below for index_last_seen
        }
    }

    // Need to spawn a new loader thread
    if !skip_loading && !used_index {
        // Create the shared index
        let shared = Arc::new(std::sync::Mutex::new(app_state::ArchiveFullIndex {
            entries: Vec::new(),
            root: root_hint.clone(),
            complete: false,
            failed: false,
            archive_mtime: None,
        }));
        app.archive_index
            .insert(archive_path.clone(), shared.clone());
        watching = true;

        let archive_clone = archive_path.clone();
        let kind_clone = kind;
        let wake = wake.clone();

        thread::spawn(move || {
            let mut implicit_root: Option<String> = None;
            let mut decided = false;
            const BATCH: usize = 200;
            const DECIDE_LIMIT: usize = 64;
            let mut buffered: Vec<(String, bool, Option<u64>)> = Vec::new();
            let mut root_candidate: Option<String> = None;
            let mut seen_root_file = false;
            let mut seen_other_root = false;
            let mut batch_buf: Vec<(String, bool, Option<u64>)> = Vec::new();

            // Closure to decide implicit root from buffered entries
            let decide_root = |root_candidate: &Option<String>,
                               seen_root_file: bool,
                               seen_other_root: bool|
             -> Option<String> {
                if !seen_root_file && !seen_other_root {
                    root_candidate.clone()
                } else {
                    None
                }
            };

            // Process a single entry name for root detection (pre-decide phase)
            fn detect_root_from_entry(
                name: &str,
                is_dir: bool,
                root_candidate: &mut Option<String>,
                seen_root_file: &mut bool,
                seen_other_root: &mut bool,
            ) {
                if let Some(slash) = name.find('/') {
                    let root = &name[..slash];
                    match root_candidate.as_ref() {
                        None => *root_candidate = Some(root.to_string()),
                        Some(existing) if existing != root => *seen_other_root = true,
                        _ => {}
                    }
                } else if is_dir {
                    match root_candidate.as_ref() {
                        None => *root_candidate = Some(name.to_string()),
                        Some(existing) if existing != name => *seen_other_root = true,
                        _ => {}
                    }
                } else {
                    *seen_root_file = true;
                }
            }

            fn flush_batch(
                shared: &std::sync::Mutex<app_state::ArchiveFullIndex>,
                batch: &mut Vec<(String, bool, Option<u64>)>,
                root: &Option<String>,
                wake: &Option<Arc<dyn Fn() + Send + Sync>>,
            ) {
                if batch.is_empty() {
                    return;
                }
                let mut idx = shared.lock().unwrap_or_else(|p| p.into_inner());
                idx.entries.append(batch);
                if idx.root.is_none() && root.is_some() {
                    idx.root = root.clone();
                }
                drop(idx);
                if let Some(wake) = wake {
                    wake();
                }
            }

            let indexing_result: std::io::Result<()> = if kind_clone == core::ContainerKind::Zip {
                // A zip's central directory (parsed once by ZipArchive::new)
                // already holds every entry's name, so listing needs no
                // per-entry I/O. Uncompressed *size*, however, is only exposed
                // through by_index(), which seeks to each entry's local header —
                // one network round-trip per entry over SFTP, i.e. minutes for a
                // large remote archive. So fetch sizes only for local files,
                // where the seek hits the OS page cache; for remote archives we
                // list from the central directory alone and leave size unknown.
                let is_remote = fileman::sftp::decode_archive_path(&archive_clone).is_some();
                fileman::archive::with_seek_reader(&archive_clone, |reader| {
                    let mut zip = zip::ZipArchive::new(reader).map_err(std::io::Error::other)?;
                    // Pre-scan all entry names to detect root (cheap — central
                    // directory is already parsed, no I/O needed).
                    for raw_name in zip.file_names() {
                        let name = core::normalize_archive_path(Path::new(raw_name));
                        if name.is_empty() {
                            continue;
                        }
                        let is_dir = raw_name.ends_with('/');
                        detect_root_from_entry(
                            &name,
                            is_dir,
                            &mut root_candidate,
                            &mut seen_root_file,
                            &mut seen_other_root,
                        );
                        if seen_root_file || seen_other_root {
                            break;
                        }
                    }
                    decided = true;
                    implicit_root = decide_root(&root_candidate, seen_root_file, seen_other_root);

                    for i in 0..zip.len() {
                        // name_for_index reads the in-memory central directory,
                        // no seek. Derive everything owned from it before the
                        // reader is borrowed again for the optional size lookup.
                        let Some(raw_name) = zip.name_for_index(i) else {
                            continue;
                        };
                        let entry_is_dir = raw_name.ends_with('/') || raw_name.ends_with('\\');
                        let name = core::normalize_archive_path(Path::new(raw_name));
                        if name.is_empty() {
                            continue;
                        }
                        let entry_size = if entry_is_dir || is_remote {
                            None
                        } else {
                            // Local only: seek to the local header for the size.
                            zip.by_index(i).ok().map(|entry| entry.size())
                        };

                        batch_buf.push((name, entry_is_dir, entry_size));
                        if batch_buf.len() >= BATCH {
                            flush_batch(&shared, &mut batch_buf, &implicit_root, &wake);
                        }
                    }
                    Ok(())
                })
            } else {
                fileman::archive::with_reader(&archive_clone, |reader| {
                    let reader: Box<dyn Read> = match kind_clone {
                        core::ContainerKind::TarBz2 => {
                            Box::new(bzip2::read::BzDecoder::new(reader))
                        }
                        core::ContainerKind::TarGz => {
                            Box::new(flate2::read::GzDecoder::new(reader))
                        }
                        core::ContainerKind::Tar => reader,
                        _ => unreachable!(),
                    };
                    let mut archive = tar::Archive::new(reader);
                    let entries = archive.entries()?;

                    for entry in entries.flatten() {
                        let path = match entry.path() {
                            Ok(path) => path,
                            Err(_) => continue,
                        };
                        let entry_is_dir = entry.header().entry_type().is_dir();
                        let entry_size = if entry_is_dir {
                            None
                        } else {
                            Some(entry.size())
                        };
                        let name = fileman::core::normalize_archive_path(&path);
                        if name.is_empty() {
                            continue;
                        }

                        if !decided {
                            buffered.push((name.clone(), entry_is_dir, entry_size));
                            detect_root_from_entry(
                                &name,
                                entry_is_dir,
                                &mut root_candidate,
                                &mut seen_root_file,
                                &mut seen_other_root,
                            );
                            if buffered.len() >= DECIDE_LIMIT || seen_root_file || seen_other_root {
                                decided = true;
                                implicit_root =
                                    decide_root(&root_candidate, seen_root_file, seen_other_root);
                                batch_buf.append(&mut buffered);
                                flush_batch(&shared, &mut batch_buf, &implicit_root, &wake);
                            }
                        } else {
                            batch_buf.push((name, entry_is_dir, entry_size));
                            if batch_buf.len() >= BATCH {
                                flush_batch(&shared, &mut batch_buf, &implicit_root, &wake);
                            }
                        }
                    }
                    Ok(())
                })
            };

            if indexing_result.is_err() {
                let mut idx = shared.lock().unwrap_or_else(|p| p.into_inner());
                idx.complete = true;
                // Mark failed so the next entry into this archive discards
                // the empty cache and re-tries — e.g. after the user fixes
                // permissions.
                idx.failed = true;
                if let Some(ref wake) = wake {
                    wake();
                }
                return;
            }

            // Flush remaining buffered entries (pre-decide phase never triggered)
            if !decided {
                implicit_root = decide_root(&root_candidate, seen_root_file, seen_other_root);
                batch_buf.append(&mut buffered);
            }
            // Flush remaining batch
            flush_batch(&shared, &mut batch_buf, &implicit_root, &wake);

            // Mark complete
            {
                let mut idx = shared.lock().unwrap_or_else(|p| p.into_inner());
                if idx.root.is_none() && implicit_root.is_some() {
                    idx.root = implicit_root;
                }
                idx.complete = true;
            }
            if let Some(ref wake) = wake {
                wake();
            }
        });
    }

    let remembered = prefer_name.clone();

    // Get current index entry count for index_last_seen
    let index_entry_count = if used_index || watching {
        app.archive_index
            .get(&archive_path)
            .map(|shared| {
                shared
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .entries
                    .len()
            })
            .unwrap_or(0)
    } else {
        0
    };

    if let Some(mtime) = fresh_mtime
        && let Some(shared) = app.archive_index.get(&archive_path)
    {
        let mut index = shared.lock().unwrap_or_else(|poison| poison.into_inner());
        if index.archive_mtime.is_none() {
            index.archive_mtime = Some(mtime);
        }
    }

    let panel_state = app.panel_mut(target_panel);
    let browser = panel_state.browser_mut();
    let initial_loading = resume_load
        .as_ref()
        .map(|l| l.is_loading())
        .unwrap_or(!skip_loading);

    let same_dir = browser.current_path == archive_path
        && matches!(&browser.browser_mode, core::BrowserMode::Container { cwd: old_cwd, .. } if *old_cwd == cwd);
    if !same_dir {
        browser.marked.clear();
    }
    browser.current_path = archive_path.clone();
    browser.browser_mode = core::BrowserMode::Container {
        kind,
        archive_path: archive_path.clone(),
        cwd: cwd.clone(),
        root: root_hint.clone(),
    };
    browser.container_root = root_hint;
    browser.entries = initial;
    browser.selected_index = 0;
    browser.top_index = 0;
    if let Some(ref name) = remembered
        && let Some(idx) = browser.entries.iter().position(|e| e.name == *name)
    {
        browser.selected_index = idx;
        browser.top_index = idx.saturating_sub(5);
    }
    browser.inline_rename = None;
    browser.dir_token = browser.dir_token.wrapping_add(1);
    browser.prefer_select_name = remembered;
    browser.watching_archive = if watching {
        Some(archive_path.clone())
    } else {
        None
    };
    browser.index_last_seen = index_entry_count;
    // Restore prior load state when resuming a cached cwd, retagging it
    // with the new generation so its batches aren't discarded as stale.
    browser.load = resume_load.unwrap_or(app_state::LoadState::Idle);
    browser.load.retag(browser.dir_token);
    // For shared-index watching there is no rx — surface progress via the
    // header overlay instead of LoadState (which requires a receiver).
    browser.progress_override = if watching {
        Some((index_entry_count, None))
    } else if used_index {
        None
    } else if initial_loading {
        Some((0, None))
    } else {
        None
    };
    browser.listing_mtime = if used_index || skip_loading {
        stored_mtime.or(fresh_mtime)
    } else {
        fresh_mtime
    };
}

fn should_show_preview(app: &app_state::AppState, panel_side: core::ActivePanel) -> bool {
    let app_state::PanelState { mode, .. } = app.panel(panel_side);
    matches!(mode, app_state::PanelMode::Preview(_))
}

fn should_show_editor(app: &app_state::AppState, panel_side: core::ActivePanel) -> bool {
    let app_state::PanelState { mode, .. } = app.panel(panel_side);
    matches!(mode, app_state::PanelMode::Edit(_))
}

fn window_rows_for(panel_height: f32, spacing: f32) -> usize {
    let row = ROW_HEIGHT + spacing;
    if panel_height <= 0.0 || row <= 0.0 {
        return 10;
    }
    ((panel_height / row).floor() as usize).max(1)
}

fn active_window_rows(app: &app_state::AppState, cache: &UiCache) -> usize {
    match app.active_panel {
        core::ActivePanel::Left => cache.left_rows,
        core::ActivePanel::Right => cache.right_rows,
    }
}

fn open_search(app: &mut app_state::AppState, mode: core::SearchMode) {
    app.search_ui = app_state::SearchUiState::Open;
    app.search_focus = true;
    app.search_mode = mode;
}

pub(crate) fn preview_rebuild_matches(preview: &mut app_state::PreviewState) {
    if preview.find_query == preview.find_query_built {
        return;
    }
    preview.find_query_built = preview.find_query.clone();
    let text = match preview.content.as_ref() {
        Some(core::PreviewContent::Text(t)) => t,
        _ => {
            preview.find_matches.clear();
            return;
        }
    };
    let query = preview.find_query.trim().to_ascii_lowercase();
    if query.is_empty() {
        preview.find_matches.clear();
        return;
    }
    let lower = text.to_ascii_lowercase();
    let qlen = query.len();
    let mut matches = Vec::new();
    let mut pos = 0;
    while let Some(offset) = lower[pos..].find(query.as_str()) {
        let abs = pos + offset;
        matches.push(abs);
        pos = abs + qlen;
    }
    preview.find_matches = matches;
    preview.find_match_num = preview
        .find_match_num
        .min(preview.find_matches.len().saturating_sub(1));
}

fn preview_scroll_to_match(preview: &mut app_state::PreviewState) {
    let Some(&idx) = preview.find_matches.get(preview.find_match_num) else {
        return;
    };
    let text = match preview.content.as_ref() {
        Some(core::PreviewContent::Text(t)) => t,
        _ => return,
    };
    let line = text[..idx].bytes().filter(|b| *b == b'\n').count();
    let line_height = preview.line_height.max(14.0);
    preview.scroll = line as f32 * line_height;
}

pub(crate) fn preview_find_next(app: &mut app_state::AppState) {
    let Some(preview) = app.preview_panel_mut() else {
        return;
    };
    preview_rebuild_matches(preview);
    if preview.find_matches.is_empty() {
        return;
    }
    preview.find_match_num = (preview.find_match_num + 1) % preview.find_matches.len();
    preview_scroll_to_match(preview);
}

pub(crate) fn preview_find_prev(app: &mut app_state::AppState) {
    let Some(preview) = app.preview_panel_mut() else {
        return;
    };
    preview_rebuild_matches(preview);
    if preview.find_matches.is_empty() {
        return;
    }
    let n = preview.find_matches.len();
    preview.find_match_num = (preview.find_match_num + n - 1) % n;
    preview_scroll_to_match(preview);
}

fn apply_panel_snapshot(
    app: &mut app_state::AppState,
    which: core::ActivePanel,
    snapshot: fileman::app_state::PanelSnapshot,
) {
    if app.search_target == Some((which, app.panel(which).active_tab)) {
        cancel_search(app);
        app.search_target = None;
    }
    match snapshot.mode {
        core::BrowserMode::Fs => {
            load_fs_directory_async(app, snapshot.current_path, which, snapshot.selected_name);
        }
        core::BrowserMode::Container {
            kind,
            archive_path,
            cwd,
            root,
        } => {
            load_container_directory_async(
                app,
                kind,
                archive_path,
                cwd,
                root,
                which,
                snapshot.selected_name,
                ContainerLoadMode::UseCache,
                None,
                None,
            );
        }
        core::BrowserMode::Remote { ref host, ref path } => {
            load_sftp_directory_async(app, host, path, which, snapshot.selected_name);
        }
        core::BrowserMode::Search { .. } => {
            let panel = app.panel_mut(which);
            let browser = panel.browser_mut();
            browser.browser_mode = snapshot.mode;
            browser.current_path = snapshot.current_path;
            browser.entries = snapshot
                .search_entries
                .as_deref()
                .unwrap_or_default()
                .to_vec();
            sort_entries(&mut browser.entries, browser.sort_mode, browser.sort_desc);
            browser.load = app_state::LoadState::Idle;
            browser.selected_index = snapshot
                .selected_name
                .and_then(|name| {
                    if let Some(path) = name.strip_prefix("fs:") {
                        return browser.entries.iter().position(|e| {
                            if let core::EntryLocation::Fs(p) = &e.location {
                                p.to_string_lossy() == path
                            } else {
                                false
                            }
                        });
                    }
                    browser.entries.iter().position(|e| e.name == name)
                })
                .unwrap_or(0);
            browser.top_index = 0;
            browser.progress_override = None;
            browser.dir_token = browser.dir_token.wrapping_add(1);
        }
    }
}

pub(crate) fn close_browser_tab(
    app: &mut app_state::AppState,
    side: core::ActivePanel,
    index: usize,
) {
    let panel = app.panel(side);
    if panel.tabs.len() <= 1 || index >= panel.tabs.len() {
        return;
    }
    if app.search_target == Some((side, index)) {
        cancel_search(app);
        app.search_target = None;
    } else if let Some((which, tab)) = app.search_target
        && which == side
        && tab > index
    {
        app.search_target = Some((which, tab - 1));
    }
    app.panel_mut(side).close_tab_at(index);
}

fn cancel_search(app: &mut app_state::AppState) {
    app.search_cancel
        .store(true, std::sync::atomic::Ordering::Relaxed);
    app.search_request_id = app.search_request_id.wrapping_add(1);
    app.search_status = app_state::SearchStatus::Idle;
}

fn start_search(app: &mut app_state::AppState) {
    navigato_support::feature(navigato_support::Feature::Search);
    let needle = app.search_query.trim().to_string();
    if needle.is_empty() {
        return;
    }
    let search_mode = app.search_mode;
    let search_case = app.search_case;
    app.search_cancel
        .store(true, std::sync::atomic::Ordering::Relaxed);
    app.search_cancel = Default::default();
    let id = app.search_request_id.wrapping_add(1);
    app.search_request_id = id;
    app.search_target = Some((app.active_panel, app.get_active_panel().active_tab));
    app.search_results.clear();
    app.search_selected = 0;
    app.search_status = app_state::SearchStatus::Running(core::SearchProgress {
        scanned: 0,
        matched: 0,
    });
    let (root, remote) = {
        let panel = app.get_active_panel();
        let browser = panel.browser();
        let remote = if let core::BrowserMode::Remote { ref host, ref path } = browser.browser_mode
        {
            Some((host.clone(), path.clone()))
        } else {
            None
        };
        (browser.current_path.clone(), remote)
    };
    app.search_remote_host = remote.as_ref().map(|(h, _)| h.clone());
    {
        app.push_history(app.active_panel);
        let panel = app.get_active_panel_mut();
        let browser = panel.browser_mut();
        browser.current_path = root.clone();
        browser.browser_mode = core::BrowserMode::Search {
            root: root.clone(),
            query: needle.clone(),
            mode: search_mode,
            case: search_case,
        };
        browser.entries.clear();
        browser.load = app_state::LoadState::Idle;
        browser.progress_override = Some((0, None));
        browser.selected_index = 0;
        browser.top_index = 0;
        browser.dir_token = browser.dir_token.wrapping_add(1);
        panel.mode = app_state::PanelMode::Browser;
    }
    let _ = app.search_tx.send(core::SearchRequest {
        id,
        cancel: Arc::clone(&app.search_cancel),
        root,
        needle,
        case: search_case,
        mode: search_mode,
        remote,
    });
}

fn refresh_active_panel(app: &mut app_state::AppState) {
    let which = app.active_panel;
    let panel = app.panel(which);
    let browser = panel.browser();
    let current_path = browser.current_path.clone();
    // Use stored neighbor name (from delete/move), or fall back to current selection
    let prefer_name = app
        .fs_last_selected_name
        .get(&current_path)
        .cloned()
        .or_else(|| {
            browser
                .entries
                .get(browser.selected_index)
                .map(|e| e.name.clone())
        });
    match browser.browser_mode.clone() {
        core::BrowserMode::Fs => {
            load_fs_directory_async(app, current_path, which, prefer_name);
        }
        core::BrowserMode::Remote { ref host, ref path } => {
            load_sftp_directory_async(app, host, path, which, prefer_name);
        }
        _ => {}
    }
}

fn refresh_fs_panels(app: &mut app_state::AppState) {
    refresh_local_panels(app);
    // Also refresh any remote panels
    let hosts: Vec<String> = [core::ActivePanel::Left, core::ActivePanel::Right]
        .iter()
        .filter_map(|&which| {
            if let core::BrowserMode::Remote { ref host, .. } =
                app.panel(which).browser().browser_mode
            {
                Some(host.clone())
            } else {
                None
            }
        })
        .collect();
    for host in hosts {
        refresh_remote_panels(app, &host);
    }
}

fn refresh_local_panels(app: &mut app_state::AppState) {
    for which in [core::ActivePanel::Left, core::ActivePanel::Right] {
        let browser = app.panel(which).browser();
        if matches!(browser.browser_mode, core::BrowserMode::Fs) {
            let path = browser.current_path.clone();
            let prefer_name = browser.prefer_select_name.clone().or_else(|| {
                browser
                    .entries
                    .get(browser.selected_index)
                    .map(|e| e.name.clone())
            });
            load_fs_directory_async(app, path, which, prefer_name);
        }
    }
}

fn refresh_remote_panels(app: &mut app_state::AppState, host: &str) {
    for which in [core::ActivePanel::Left, core::ActivePanel::Right] {
        let browser = app.panel(which).browser();
        if let core::BrowserMode::Remote {
            host: ref h,
            ref path,
        } = browser.browser_mode.clone()
            && h == host
        {
            let path = path.clone();
            let prefer_name = browser.prefer_select_name.clone().or_else(|| {
                browser
                    .entries
                    .get(browser.selected_index)
                    .map(|e| e.name.clone())
            });
            load_sftp_directory_async(app, host, &path, which, prefer_name);
        }
    }
}

fn reload_panel(app: &mut app_state::AppState, which: core::ActivePanel) {
    let (mode, current_path, selected_name) = {
        let panel = app.panel(which);
        let browser = panel.browser();
        (
            browser.browser_mode.clone(),
            browser.current_path.clone(),
            browser
                .entries
                .get(browser.selected_index)
                .map(|entry| entry.name.clone()),
        )
    };
    match mode {
        core::BrowserMode::Fs => {
            load_fs_directory_async(app, current_path, which, selected_name);
        }
        core::BrowserMode::Container {
            kind,
            archive_path,
            cwd,
            root,
        } => load_container_directory_async(
            app,
            kind,
            archive_path,
            cwd,
            root,
            which,
            selected_name,
            ContainerLoadMode::ForceReload,
            None,
            None,
        ),
        core::BrowserMode::Remote { ref host, ref path } => {
            load_sftp_directory_async(app, host, path, which, selected_name);
        }
        core::BrowserMode::Search { .. } => {
            let panel = app.panel_mut(which);
            let browser = panel.browser_mut();
            sort_entries(&mut browser.entries, browser.sort_mode, browser.sort_desc);
            if let Some(name) = selected_name
                && let Some(idx) = browser.entries.iter().position(|entry| entry.name == name)
            {
                browser.selected_index = idx;
            }
            if browser.selected_index < browser.top_index {
                browser.top_index = browser.selected_index;
            }
        }
    }
}

/// One directory or archive whose mtime is checked when the window gains focus.
struct FocusProbe {
    target: FocusTarget,
    stored: SystemTime,
    source: FocusSource,
}

enum FocusTarget {
    Panel {
        side: core::ActivePanel,
        dir_token: u64,
    },
    Parent {
        side: core::ActivePanel,
        path: PathBuf,
    },
    Archive(PathBuf),
}

enum FocusSource {
    Local(PathBuf),
    Remote {
        path: String,
        session: Arc<Mutex<fileman::sftp::SftpSession>>,
    },
}

struct FocusMtimeHit {
    target: FocusTarget,
    stored: SystemTime,
    current: Option<SystemTime>,
}

struct FocusMtimeReport {
    hits: Vec<FocusMtimeHit>,
}

fn mtime_is_newer(stored: SystemTime, current: Option<SystemTime>) -> bool {
    match current {
        Some(now) => now > stored,
        None => false,
    }
}

fn parse_sftp_listing_path(path: &Path) -> Option<(String, String)> {
    let mut parts = path.components();
    if !matches!(parts.next(), Some(std::path::Component::RootDir)) {
        return None;
    }
    match parts.next() {
        Some(std::path::Component::Normal(name)) if name == "sftp" => {}
        _ => return None,
    }
    let host = match parts.next() {
        Some(std::path::Component::Normal(name)) => name.to_str()?.to_string(),
        _ => return None,
    };
    let mut remote = String::new();
    for part in parts {
        let std::path::Component::Normal(name) = part else {
            return None;
        };
        remote.push('/');
        remote.push_str(name.to_str()?);
    }
    if remote.is_empty() {
        remote = "/".to_string();
    }
    Some((host, remote))
}

fn remote_parent(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "/" {
        return "/".to_string();
    }
    match trimmed.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(pos) => trimmed[..pos].to_string(),
    }
}

fn remote_paths_eq(left: &str, right: &str) -> bool {
    fn normalize(path: &str) -> &str {
        let trimmed = path.trim_end_matches('/');
        if trimmed.is_empty() { "/" } else { trimmed }
    }
    normalize(left) == normalize(right)
}

fn remote_session(
    app: &app_state::AppState,
    host: &str,
) -> Option<Arc<Mutex<fileman::sftp::SftpSession>>> {
    app.sftp_sessions.get(host).cloned()
}

fn listing_source(
    app: &app_state::AppState,
    browser: &app_state::BrowserState,
) -> Option<FocusSource> {
    match browser.browser_mode {
        core::BrowserMode::Fs => Some(FocusSource::Local(browser.current_path.clone())),
        core::BrowserMode::Remote { ref host, ref path } => {
            let session = remote_session(app, host)?;
            Some(FocusSource::Remote {
                path: path.clone(),
                session,
            })
        }
        core::BrowserMode::Container {
            ref archive_path, ..
        } => archive_source(app, archive_path),
        core::BrowserMode::Search { .. } => None,
    }
}

fn archive_source(app: &app_state::AppState, archive_path: &Path) -> Option<FocusSource> {
    if let Some((host, remote)) = fileman::sftp::decode_archive_path(archive_path) {
        let session = remote_session(app, &host)?;
        Some(FocusSource::Remote {
            path: remote,
            session,
        })
    } else {
        Some(FocusSource::Local(archive_path.to_path_buf()))
    }
}

fn parent_source(app: &app_state::AppState, path: &Path) -> Option<FocusSource> {
    if let Some((host, remote)) = parse_sftp_listing_path(path) {
        let session = remote_session(app, &host)?;
        Some(FocusSource::Remote {
            path: remote,
            session,
        })
    } else {
        Some(FocusSource::Local(path.to_path_buf()))
    }
}

fn panel_shows_archive(browser: &app_state::BrowserState, archive: &Path) -> bool {
    match browser.browser_mode {
        core::BrowserMode::Container {
            archive_path: ref open,
            ..
        } => open == archive,
        _ => false,
    }
}

fn associated_archives(app: &app_state::AppState, side: core::ActivePanel) -> Vec<PathBuf> {
    let keys: Vec<PathBuf> = app.archive_index.keys().cloned().collect();
    let browser = app.panel(side).browser();
    match browser.browser_mode {
        core::BrowserMode::Container {
            ref archive_path, ..
        } => vec![archive_path.clone()],
        core::BrowserMode::Fs => keys
            .into_iter()
            .filter(|path| path.parent() == Some(browser.current_path.as_path()))
            .collect(),
        core::BrowserMode::Remote { ref host, ref path } => keys
            .into_iter()
            .filter(|archive| {
                fileman::sftp::decode_archive_path(archive).is_some_and(|(archive_host, remote)| {
                    &archive_host == host && remote_paths_eq(&remote_parent(&remote), path)
                })
            })
            .collect(),
        core::BrowserMode::Search { .. } => Vec::new(),
    }
}

fn archive_is_open(app: &app_state::AppState, archive: &Path) -> bool {
    [core::ActivePanel::Left, core::ActivePanel::Right]
        .into_iter()
        .any(|side| panel_shows_archive(app.panel(side).browser(), archive))
}

fn archive_in_visible_directory(app: &app_state::AppState, archive: &Path) -> bool {
    [core::ActivePanel::Left, core::ActivePanel::Right]
        .into_iter()
        .any(|side| {
            let browser = app.panel(side).browser();
            match browser.browser_mode {
                core::BrowserMode::Fs => archive.parent() == Some(browser.current_path.as_path()),
                core::BrowserMode::Remote { ref host, ref path } => {
                    fileman::sftp::decode_archive_path(archive).is_some_and(
                        |(archive_host, remote)| {
                            &archive_host == host && remote_paths_eq(&remote_parent(&remote), path)
                        },
                    )
                }
                _ => false,
            }
        })
}

fn collect_focus_probes(app: &app_state::AppState) -> Vec<FocusProbe> {
    let mut probes = Vec::new();
    for side in [core::ActivePanel::Left, core::ActivePanel::Right] {
        let browser = app.panel(side).browser();
        if let Some(stored) = browser.listing_mtime
            && let Some(source) = listing_source(app, browser)
        {
            probes.push(FocusProbe {
                target: FocusTarget::Panel {
                    side,
                    dir_token: browser.dir_token,
                },
                stored,
                source,
            });
        }
        for cached in &browser.parent_cache {
            if let Some(stored) = cached.dir_mtime
                && let Some(source) = parent_source(app, &cached.current_path)
            {
                probes.push(FocusProbe {
                    target: FocusTarget::Parent {
                        side,
                        path: cached.current_path.clone(),
                    },
                    stored,
                    source,
                });
            }
        }
    }
    let indexed: Vec<(PathBuf, SystemTime)> = app
        .archive_index
        .iter()
        .filter_map(|(path, index)| {
            let stored = index
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .archive_mtime?;
            Some((path.clone(), stored))
        })
        .collect();
    for (path, stored) in indexed {
        if archive_is_open(app, &path) || !archive_in_visible_directory(app, &path) {
            continue;
        }
        if let Some(source) = archive_source(app, &path) {
            probes.push(FocusProbe {
                target: FocusTarget::Archive(path),
                stored,
                source,
            });
        }
    }
    probes
}

fn stat_focus_source(source: &FocusSource) -> Option<SystemTime> {
    match source {
        FocusSource::Local(path) => fs::metadata(path).and_then(|meta| meta.modified()).ok(),
        FocusSource::Remote { path, session } => {
            let locked = session.lock().unwrap_or_else(|poison| poison.into_inner());
            let secs = locked.sftp.stat(path).ok()?.mtime?;
            Some(unix_secs_to_system_time(u64::from(secs)))
        }
    }
}

fn drop_archive_cache(app: &mut app_state::AppState, archive: &Path) {
    app.archive_index.remove(archive);
    app.container_dir_cache.retain(|key, _| key.0 != archive);
}

fn queue_reload(
    reloads: &mut Vec<(core::ActivePanel, Option<SystemTime>)>,
    side: core::ActivePanel,
    stamp: Option<SystemTime>,
) {
    if let Some(existing) = reloads.iter_mut().find(|reload| reload.0 == side) {
        if existing.1.is_none() {
            existing.1 = stamp;
        }
    } else {
        reloads.push((side, stamp));
    }
}

fn apply_focus_report(app: &mut app_state::AppState, report: FocusMtimeReport) -> bool {
    let mut reloads: Vec<(core::ActivePanel, Option<SystemTime>)> = Vec::new();
    let mut parent_hits = Vec::new();
    let mut stale_archives = Vec::new();

    for hit in report.hits {
        let Some(now) = hit.current else {
            continue;
        };
        if !mtime_is_newer(hit.stored, Some(now)) {
            continue;
        }
        match hit.target {
            FocusTarget::Panel { side, dir_token } => {
                let browser = app.panel(side).browser();
                if browser.dir_token == dir_token && browser.listing_mtime == Some(hit.stored) {
                    queue_reload(&mut reloads, side, Some(now));
                }
            }
            FocusTarget::Parent { side, path } => parent_hits.push((side, path, hit.stored)),
            FocusTarget::Archive(path) => {
                let matches_stamp = app.archive_index.get(&path).is_some_and(|shared| {
                    shared
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .archive_mtime
                        == Some(hit.stored)
                });
                if matches_stamp {
                    for side in [core::ActivePanel::Left, core::ActivePanel::Right] {
                        if panel_shows_archive(app.panel(side).browser(), &path) {
                            queue_reload(&mut reloads, side, Some(now));
                        }
                    }
                    stale_archives.push(path);
                }
            }
        }
    }

    let queued: Vec<core::ActivePanel> = reloads.iter().map(|reload| reload.0).collect();
    for side in queued {
        for path in associated_archives(app, side) {
            for other in [core::ActivePanel::Left, core::ActivePanel::Right] {
                if other != side && panel_shows_archive(app.panel(other).browser(), &path) {
                    queue_reload(&mut reloads, other, None);
                }
            }
            if !stale_archives.iter().any(|existing| existing == &path) {
                stale_archives.push(path);
            }
        }
    }

    let mut changed = !reloads.is_empty() || !stale_archives.is_empty();
    for (side, path, stored) in parent_hits {
        if reloads.iter().any(|reload| reload.0 == side) {
            continue;
        }
        let browser = app.panel_mut(side).browser_mut();
        let Some(index) = browser
            .parent_cache
            .iter()
            .position(|cached| cached.current_path == path && cached.dir_mtime == Some(stored))
        else {
            continue;
        };
        browser.parent_cache.truncate(index);
        changed = true;
    }

    for path in &stale_archives {
        drop_archive_cache(app, path);
    }
    for (side, stamp) in reloads {
        {
            let browser = app.panel_mut(side).browser_mut();
            browser.parent_cache.clear();
            if let Some(mtime) = stamp {
                browser.listing_mtime = Some(mtime);
            }
        }
        reload_panel(app, side);
        changed = true;
    }
    changed
}

fn begin_focus_probe(runtime: &mut Runtime) {
    let probes = collect_focus_probes(&runtime.app);
    if probes.is_empty() {
        return;
    }
    runtime.focus_inflight = true;
    let tx = runtime.focus_tx.clone();
    let wake = runtime.app.wake.clone();
    thread::spawn(move || {
        let hits = probes
            .into_iter()
            .map(|probe| FocusMtimeHit {
                current: stat_focus_source(&probe.source),
                target: probe.target,
                stored: probe.stored,
            })
            .collect();
        let _ = tx.send(FocusMtimeReport { hits });
        if let Some(wake) = wake {
            wake();
        }
    });
}

fn note_window_focus(runtime: &mut Runtime) {
    if runtime.focus_inflight {
        runtime.focus_again = true;
        return;
    }
    begin_focus_probe(runtime);
}

fn poll_focus_mtime(runtime: &mut Runtime) -> bool {
    let mut changed = false;
    let mut saw_report = false;
    while let Ok(report) = runtime.focus_rx.try_recv() {
        saw_report = true;
        if apply_focus_report(&mut runtime.app, report) {
            changed = true;
        }
    }
    if saw_report {
        runtime.focus_inflight = false;
        if runtime.focus_again {
            runtime.focus_again = false;
            begin_focus_probe(runtime);
        }
    }
    changed
}

#[cfg(unix)]
fn open_props_dialog(app: &mut app_state::AppState) {
    let panel = app.get_active_panel();
    let browser = panel.browser();
    if !matches!(browser.browser_mode, core::BrowserMode::Fs) {
        return;
    }
    if browser.entries.is_empty() {
        return;
    }
    let entry = &browser.entries[browser.selected_index];
    if entry.name == ".." {
        return;
    }
    let core::EntryLocation::Fs(path) = &entry.location else {
        return;
    };
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) => {
            eprintln!("Failed to read metadata: {e}");
            return;
        }
    };
    let mode = meta.mode();
    let uid = meta.uid();
    let gid = meta.gid();
    let file_type = file_type_label(&meta);
    let is_dir = meta.is_dir();
    let user_label = users::get_user_by_uid(uid)
        .map(|user| user.name().to_string_lossy().into_owned())
        .unwrap_or_else(|| uid.to_string());
    let group_label = users::get_group_by_gid(gid)
        .map(|group| group.name().to_string_lossy().into_owned())
        .unwrap_or_else(|| gid.to_string());

    let size = if meta.is_file() {
        Some(meta.len())
    } else {
        None
    };
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs());

    app.open_modal(app_state::Modal::Props(app_state::PropsDialog {
        target: path.clone(),
        original: app_state::FileProps {
            mode,
            uid,
            gid,
            file_type,
            is_dir,
            user_label: user_label.clone(),
            group_label: group_label.clone(),
            size,
            modified,
        },
        current: app_state::FilePropsEdit {
            mode: mode & 0o777,
            user: user_label,
            group: group_label,
        },
        error: None,
    }));
}

fn file_type_label(meta: &std::fs::Metadata) -> String {
    let file_type = meta.file_type();
    if file_type.is_dir() {
        "Directory".to_string()
    } else if file_type.is_file() {
        "Regular file".to_string()
    } else if file_type.is_symlink() {
        "Symlink".to_string()
    } else {
        #[cfg(unix)]
        {
            if file_type.is_block_device() {
                return "Block device".to_string();
            }
            if file_type.is_char_device() {
                return "Character device".to_string();
            }
            if file_type.is_fifo() {
                return "FIFO".to_string();
            }
            if file_type.is_socket() {
                return "Socket".to_string();
            }
        }
        "Unknown".to_string()
    }
}

#[cfg(not(unix))]
fn open_props_dialog(app: &mut app_state::AppState) {
    let panel = app.get_active_panel();
    let browser = panel.browser();
    if browser.entries.is_empty() {
        return;
    }
    let entry = &browser.entries[browser.selected_index];
    if entry.name == ".." {
        return;
    }
    let core::EntryLocation::Fs(path) = &entry.location else {
        return;
    };
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("Failed to read metadata: {e}");
            return;
        }
    };
    let file_type = file_type_label(&meta);
    let size = if meta.is_file() {
        Some(meta.len())
    } else {
        None
    };
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    app.open_modal(app_state::Modal::Props(app_state::PropsDialog {
        target: path.clone(),
        original: app_state::FileProps {
            mode: 0,
            uid: 0,
            gid: 0,
            file_type,
            is_dir: meta.is_dir(),
            user_label: String::new(),
            group_label: String::new(),
            size,
            modified,
        },
        current: app_state::FilePropsEdit {
            mode: 0,
            user: String::new(),
            group: String::new(),
        },
        error: None,
    }));
}

struct Runtime {
    window: winit::window::Window,
    window_id: winit::window::WindowId,
    context: bg::Context,
    surface: blade_graphics::Surface,
    surface_config: bg::SurfaceConfig,
    surface_info: blade_graphics::SurfaceInfo,
    command_encoder: blade_graphics::CommandEncoder,
    last_sync: Option<blade_graphics::SyncPoint>,
    pending_view: Option<bg::TextureView>,
    egui_ctx: egui::Context,
    egui_state: egui_winit::State,
    painter: be::GuiPainter,
    size: winit::dpi::PhysicalSize<u32>,
    app: app_state::AppState,
    ui_cache: UiCache,
    image_cache: ImageCache,
    highlight_cache: HashMap<String, egui::text::LayoutJob>,
    highlight_pending: HashSet<String>,
    highlight_req_tx: mpsc::Sender<HighlightRequest>,
    highlight_res_rx: mpsc::Receiver<HighlightResult>,
    highlight_results: VecDeque<HighlightResult>,
    image_req_tx: mpsc::Sender<ImageRequest>,
    image_res_rx: mpsc::Receiver<ImageResponse>,
    image_pending: VecDeque<ImageResponse>,
    needs_redraw: bool,
    /// Earliest time egui has requested a repaint via `request_repaint_after`.
    next_repaint: Option<std::time::Instant>,
    /// Mtime checks started when the window gains focus. The worker stats off
    /// the UI thread and the redraw drains the report.
    focus_tx: mpsc::Sender<FocusMtimeReport>,
    focus_rx: mpsc::Receiver<FocusMtimeReport>,
    focus_inflight: bool,
    focus_again: bool,
}

impl Runtime {
    fn finish_frame(&mut self) -> Result<(), String> {
        if let Some(ref sync) = self.last_sync {
            self.context
                .wait_for(sync, !0)
                .map_err(|error| format!("GPU frame wait failed: {error:?}"))?;
        }
        if let Some(view) = self.pending_view.take() {
            self.context.destroy_texture_view(view);
        }
        self.last_sync = None;
        Ok(())
    }

    fn shutdown(&mut self) {
        self.app
            .search_cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.image_cache.textures.clear();
        self.image_cache.meta.clear();
        self.image_cache.failures.clear();
        self.image_cache.order.clear();
        self.image_cache.pending.clear();
        self.image_cache.refining.clear();
        self.highlight_cache.clear();
        self.highlight_pending.clear();
        if let Err(error) = self.finish_frame() {
            log::error!("{error}");
            return;
        }
        self.context
            .destroy_command_encoder(&mut self.command_encoder);
        self.painter.destroy(&self.context);
        self.context.destroy_surface(&mut self.surface);
    }
}

struct App {
    runtime: Option<Runtime>,
    proxy: winit::event_loop::EventLoopProxy<UserEvent>,
    /// Startup paths for left and right panels (local path or "host:path")
    start_paths: [Option<String>; 2],
}

impl App {
    fn new(
        proxy: winit::event_loop::EventLoopProxy<UserEvent>,
        left: Option<String>,
        right: Option<String>,
    ) -> Self {
        Self {
            runtime: None,
            proxy,
            start_paths: [left, right],
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum UserEvent {
    Wake,
}

impl winit::application::ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &winit::event_loop::ActiveEventLoop) {
        if self.runtime.is_some() {
            return;
        }

        #[allow(unused_mut)]
        let mut window_attributes = winit::window::WindowAttributes::default()
            .with_title("FileMan")
            .with_window_icon(app_icon());
        #[cfg(target_os = "linux")]
        {
            use winit::platform::wayland::WindowAttributesExtWayland;
            use winit::platform::x11::WindowAttributesExtX11;
            window_attributes =
                WindowAttributesExtWayland::with_name(window_attributes, "fileman", "fileman");
            window_attributes =
                WindowAttributesExtX11::with_name(window_attributes, "fileman", "fileman");
        }
        let window = event_loop
            .create_window(window_attributes)
            .expect("create window");
        let window_id = window.id();

        let context = unsafe {
            match bg::Context::init(bg::ContextDesc {
                presentation: true,
                xr: None,
                ray_tracing: false,
                validation: cfg!(debug_assertions),
                timing: false,
                capture: false,
                overlay: false,
                // Vulkan PCI ID, not an adapter index. None = first supported GPU.
                device_id: None,
            }) {
                Ok(context) => context,
                Err(err) => {
                    let body = format!(
                        "Failed to initialize GPU context:\n{err:?}\n\n{}",
                        surface_error_help()
                    );
                    navigato_support::failure(navigato_support::Failure::GpuInitialization);
                    fatal_error_dialog("FileMan: GPU initialization failed", &body);
                    event_loop.exit();
                    return;
                }
            }
        };
        let size = window.inner_size();
        let surface_config = bg::SurfaceConfig {
            size: bg::Extent {
                width: size.width.max(1),
                height: size.height.max(1),
                depth: 1,
            },
            usage: bg::TextureUsage::TARGET,
            ..bg::SurfaceConfig::default()
        };
        let surface = match context.create_surface_configured(&window, surface_config) {
            Ok(surface) => surface,
            Err(err) => {
                let body = format!(
                    "Failed to create GPU surface:\n{err:?}\n\n{}",
                    surface_error_help()
                );
                navigato_support::failure(navigato_support::Failure::SurfaceCreation);
                fatal_error_dialog("FileMan: GPU surface creation failed", &body);
                event_loop.exit();
                return;
            }
        };
        let surface_info = surface.info();

        let egui_ctx = egui::Context::default();
        let egui_state = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
            None,
        );

        let painter = be::GuiPainter::new(surface_info, &context);
        let command_encoder = context.create_command_encoder(bg::CommandEncoderDesc {
            name: "egui",
            buffer_count: 1,
        });

        let [left_start, right_start] = std::mem::take(&mut self.start_paths);
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        // Resolve local starting dirs for BrowserState initialisation (remote paths use cwd as placeholder)
        let left_local = left_start
            .as_deref()
            .and_then(|s| {
                if parse_remote_path(s).is_none() {
                    Some(PathBuf::from(s))
                } else {
                    None
                }
            })
            .unwrap_or_else(|| cwd.clone());
        let right_local = right_start
            .as_deref()
            .and_then(|s| {
                if parse_remote_path(s).is_none() {
                    Some(PathBuf::from(s))
                } else {
                    None
                }
            })
            .unwrap_or_else(|| cwd.clone());
        let sftp_sessions_shared: Arc<
            std::sync::Mutex<HashMap<String, Arc<std::sync::Mutex<fileman::sftp::SftpSession>>>>,
        > = Arc::new(std::sync::Mutex::new(HashMap::new()));
        // Register the shared map globally so archive streaming can access sessions.
        fileman::sftp::init_shared_registry(sftp_sessions_shared.clone());
        let transfer_progress = Arc::new(core::TransferProgress::new());
        let io_cancel_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (io_tx, io_rx, io_cancel_tx) = workers::start_io_worker(
            sftp_sessions_shared.clone(),
            transfer_progress.clone(),
            Some(Arc::new({
                let proxy = self.proxy.clone();
                move || {
                    let _ = proxy.send_event(UserEvent::Wake);
                }
            })),
            io_cancel_flag.clone(),
        );
        let (preview_tx, preview_rx) = workers::start_preview_worker(
            Some(Arc::new({
                let proxy = self.proxy.clone();
                move || {
                    let _ = proxy.send_event(UserEvent::Wake);
                }
            })),
            sftp_sessions_shared.clone(),
            transfer_progress.clone(),
        );
        let worker_wake: Arc<dyn Fn() + Send + Sync> = Arc::new({
            let proxy = self.proxy.clone();
            move || {
                let _ = proxy.send_event(UserEvent::Wake);
            }
        });
        let dir_size_gen = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let remote_dir_size_gen = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let (dir_size_tx, dir_size_rx) =
            workers::start_dir_size_worker(Some(worker_wake.clone()), Arc::clone(&dir_size_gen));
        let (remote_dir_size_tx, remote_dir_size_rx) = workers::start_remote_dir_size_worker(
            sftp_sessions_shared.clone(),
            Some(worker_wake.clone()),
            Arc::clone(&remote_dir_size_gen),
        );
        let (search_tx, search_rx) =
            workers::start_search_worker(Some(worker_wake), sftp_sessions_shared.clone());
        let (image_req_tx, image_req_rx) = mpsc::channel::<ImageRequest>();
        let (image_res_tx, image_res_rx) = wake_channel::<ImageResponse>(&self.proxy);
        let (highlight_req_tx, highlight_req_rx) = mpsc::channel::<HighlightRequest>();
        let (highlight_res_tx, highlight_res_rx) = wake_channel::<HighlightResult>(&self.proxy);
        let (edit_tx, edit_rx) = mpsc::channel::<core::EditLoadRequest>();
        let (edit_res_tx, edit_res_rx) = wake_channel::<core::EditLoadResult>(&self.proxy);

        // Full-decode thread: handles expensive tier-3 decodes so the
        // fast preview thread stays responsive for tier 1/2.
        let (full_decode_tx, full_decode_rx) = mpsc::channel::<(String, Vec<u8>)>();
        let full_res_tx = image_res_tx.clone();
        thread::spawn(move || {
            while let Ok((mut key, mut data)) = full_decode_rx.recv() {
                // Drain stale: only decode the latest request
                while let Ok((newer_key, newer_data)) = full_decode_rx.try_recv() {
                    key = newer_key;
                    data = newer_data;
                }
                if let Some((decoded, meta)) =
                    image_decode::decode_image_bytes(&data, MAX_TEXTURE_SIDE)
                {
                    let refining = false;
                    let _ = full_res_tx.send(ImageResponse::Ok(ImageResult {
                        key,
                        image: decoded,
                        meta,
                        refining,
                    }));
                }
            }
        });

        // Fast preview thread: reads files, sends tier 1/2 instantly,
        // then forwards to the full-decode thread for tier 3.
        let image_sftp = sftp_sessions_shared.clone();
        let image_progress = transfer_progress.clone();
        thread::spawn(move || {
            let mut pending: Option<ImageRequest> = None;
            loop {
                let mut req = match pending.take() {
                    Some(req) => req,
                    None => match image_req_rx.recv() {
                        Ok(req) => req,
                        Err(_) => break,
                    },
                };
                // Skip stale requests; send cancellation so their pending state clears.
                while let Ok(newer) = image_req_rx.try_recv() {
                    let _ = image_res_tx.send(ImageResponse::Err {
                        key: req.key,
                        message: String::new(), // empty = cancelled, not a real decode failure
                    });
                    req = newer;
                }

                // Remote: do not hold the session mutex across the download, and
                // abort if the user has already moved on to another file.
                if let ImageSource::Remote { ref host, ref path } = req.source {
                    let key = req.key.clone();
                    let host = host.clone();
                    let path = path.clone();
                    let session = image_sftp
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .get(&host)
                        .cloned();
                    let conn =
                        session.map(|s| s.lock().unwrap_or_else(|p| p.into_inner()).sftp.clone());
                    let Some(conn) = conn else {
                        let _ = image_res_tx.send(ImageResponse::Err {
                            key: req.key,
                            message: "Failed to read image data".to_string(),
                        });
                        continue;
                    };
                    let stat = conn.stat(&path).ok();
                    image_progress.reset(stat.and_then(|s| s.size).unwrap_or(0));
                    let mut file = match fileman::sftp::open_remote_reader(&conn, &path) {
                        Ok(f) => f,
                        Err(_) => {
                            let _ = image_res_tx.send(ImageResponse::Err {
                                key: req.key,
                                message: "Failed to read image data".to_string(),
                            });
                            continue;
                        }
                    };
                    let mut buf = Vec::new();
                    let mut chunk = vec![0u8; 32 * 1024];
                    const PREFIX: usize = 128 * 1024;
                    let mut tried_prefix = false;
                    let mut aborted = None;
                    loop {
                        if let Ok(newer) = image_req_rx.try_recv() {
                            aborted = Some(newer);
                            break;
                        }
                        match file.read(&mut chunk) {
                            Ok(0) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&chunk[..n]);
                                image_progress.add(n as u64);
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(_) => break,
                        }
                        if !tried_prefix && buf.len() >= PREFIX {
                            tried_prefix = true;
                            if let Some((image, meta)) =
                                image_decode::decode_prefix_preview(&buf, MAX_TEXTURE_SIDE)
                            {
                                let _ = image_res_tx.send(ImageResponse::Ok(ImageResult {
                                    key: key.clone(),
                                    image,
                                    meta,
                                    refining: true,
                                }));
                            }
                        }
                    }
                    if let Some(newer) = aborted {
                        let _ = image_res_tx.send(ImageResponse::Err {
                            key,
                            message: String::new(),
                        });
                        pending = Some(newer);
                        continue;
                    }
                    if !tried_prefix
                        && !buf.is_empty()
                        && let Some((image, meta)) =
                            image_decode::decode_prefix_preview(&buf, MAX_TEXTURE_SIDE)
                    {
                        let _ = image_res_tx.send(ImageResponse::Ok(ImageResult {
                            key: key.clone(),
                            image,
                            meta,
                            refining: true,
                        }));
                    }
                    if buf.is_empty() {
                        let _ = image_res_tx.send(ImageResponse::Err {
                            key: req.key,
                            message: "Failed to read image data".to_string(),
                        });
                        continue;
                    }
                    let data = buf;
                    if image_decode::is_jpeg(&data) {
                        if let Some((dc, dc_meta)) =
                            image_decode::decode_jpeg_dc_preview(&data, MAX_TEXTURE_SIDE)
                        {
                            let _ = image_res_tx.send(ImageResponse::Ok(ImageResult {
                                key: key.clone(),
                                image: dc,
                                meta: dc_meta,
                                refining: true,
                            }));
                        }
                        let _ = full_decode_tx.send((req.key, data));
                        continue;
                    }
                    if image_decode::is_gif(&data) {
                        if let Some((first, meta)) =
                            image_decode::decode_gif_first_frame(&data, MAX_TEXTURE_SIDE)
                        {
                            let _ = image_res_tx.send(ImageResponse::Ok(ImageResult {
                                key: key.clone(),
                                image: image_decode::DecodedImage::Static(first),
                                meta,
                                refining: true,
                            }));
                        }
                        let _ = full_decode_tx.send((req.key, data));
                        continue;
                    }
                    if let Some((decoded, meta)) =
                        image_decode::decode_image_bytes(&data, MAX_TEXTURE_SIDE)
                    {
                        let _ = image_res_tx.send(ImageResponse::Ok(ImageResult {
                            key: req.key,
                            image: decoded,
                            meta,
                            refining: false,
                        }));
                    } else {
                        let _ = image_res_tx.send(ImageResponse::Err {
                            key: req.key,
                            message: "Unsupported image format".to_string(),
                        });
                    }
                    continue;
                }

                let raw_bytes: Option<Vec<u8>> = match req.source {
                    ImageSource::Fs(ref path) => std::fs::read(path).ok(),
                    ImageSource::Container {
                        kind,
                        ref archive_path,
                        ref inner_path,
                    } => fileman::core::read_container_bytes_prefix(
                        kind,
                        archive_path,
                        inner_path,
                        usize::MAX,
                    )
                    .ok(),
                    ImageSource::Remote { .. } => unreachable!(),
                };
                let Some(data) = raw_bytes else {
                    let _ = image_res_tx.send(ImageResponse::Err {
                        key: req.key,
                        message: "Failed to read image data".to_string(),
                    });
                    continue;
                };

                // For animated GIFs: send the first frame immediately,
                // forward full decode to the dedicated thread.
                if image_decode::is_gif(&data) {
                    if let Some((first, meta)) =
                        image_decode::decode_gif_first_frame(&data, MAX_TEXTURE_SIDE)
                    {
                        let _ = image_res_tx.send(ImageResponse::Ok(ImageResult {
                            key: req.key.clone(),
                            image: image_decode::DecodedImage::Static(first),
                            meta,
                            refining: true,
                        }));
                    }
                    let _ = full_decode_tx.send((req.key, data));
                    continue;
                }

                // For JPEGs: three-tier progressive loading:
                //   1. EXIF thumbnail (instant, ~160×120)
                //   2. DC-only 1/8-scale (fast, parses entropy stream)
                //   3. Full decode (forwarded to dedicated thread)
                if image_decode::is_jpeg(&data) {
                    // Tier 1: EXIF thumbnail — near-instant
                    if let Some((thumb, thumb_meta)) =
                        image_decode::decode_jpeg_exif_thumbnail(&data, MAX_TEXTURE_SIDE)
                    {
                        let _ = image_res_tx.send(ImageResponse::Ok(ImageResult {
                            key: req.key.clone(),
                            image: thumb,
                            meta: thumb_meta,
                            refining: true,
                        }));
                    }
                    // Tier 2: DC-only 1/8 scale — good quality preview
                    if let Some((dc, dc_meta)) =
                        image_decode::decode_jpeg_dc_preview(&data, MAX_TEXTURE_SIDE)
                    {
                        let _ = image_res_tx.send(ImageResponse::Ok(ImageResult {
                            key: req.key.clone(),
                            image: dc,
                            meta: dc_meta,
                            refining: true,
                        }));
                    }
                    // Tier 3: forward to full-decode thread
                    let _ = full_decode_tx.send((req.key, data));
                    continue;
                }

                // Other formats: decode directly (typically fast)
                if let Some((decoded, meta)) =
                    image_decode::decode_image_bytes(&data, MAX_TEXTURE_SIDE)
                {
                    let _ = image_res_tx.send(ImageResponse::Ok(ImageResult {
                        key: req.key,
                        image: decoded,
                        meta,
                        refining: false,
                    }));
                } else {
                    let _ = image_res_tx.send(ImageResponse::Err {
                        key: req.key,
                        message: "Unsupported image format".to_string(),
                    });
                }
            }
        });

        thread::spawn(move || {
            while let Ok(req) = highlight_req_rx.recv() {
                let job = highlight_text_job(&req.text, req.ext.as_deref(), req.theme_kind);
                let _ = highlight_res_tx.send(HighlightResult { key: req.key, job });
            }
        });

        {
            let sftp_sessions = sftp_sessions_shared.clone();
            thread::spawn(move || {
                while let Ok(req) = edit_rx.recv() {
                    // `failed` distinguishes an explanatory message (binary /
                    // unreadable / no session) from real file contents, so the
                    // editor can refuse to save over the file.
                    let (text, failed) = if let Some((host, remote_path)) = req.remote {
                        let session = sftp_sessions
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .get(&host)
                            .cloned();
                        match session {
                            Some(session) => {
                                let locked = session.lock().unwrap_or_else(|p| p.into_inner());
                                match fileman::sftp::read_file_full(&locked.sftp, &remote_path) {
                                    Ok(bytes) => match String::from_utf8(bytes) {
                                        Ok(text) => (text, false),
                                        Err(_) => {
                                            ("Refusing to edit binary file.".to_string(), true)
                                        }
                                    },
                                    Err(e) => (format!("Failed to read remote file: {e}"), true),
                                }
                            }
                            None => (format!("No SFTP session for host: {host}"), true),
                        }
                    } else {
                        match std::fs::read(&req.path) {
                            Ok(bytes) => match String::from_utf8(bytes) {
                                Ok(text) => (text, false),
                                Err(_) => ("Refusing to edit binary file.".to_string(), true),
                            },
                            Err(e) => (format!("Failed to read file: {e}"), true),
                        }
                    };
                    let crlf = text.contains("\r\n");
                    let text = if crlf {
                        text.replace("\r\n", "\n")
                    } else {
                        text
                    };
                    let _ = edit_res_tx.send(core::EditLoadResult {
                        id: req.id,
                        path: req.path,
                        text,
                        crlf,
                        failed,
                    });
                }
            });
        }

        let loaded_settings = fileman::settings::load();
        let mut app = app_state::AppState {
            left_panel: app_state::PanelState {
                tabs: vec![app_state::BrowserState {
                    browser_mode: core::BrowserMode::Fs,
                    current_path: left_local.clone(),
                    selected_index: 0,
                    entries: Vec::new(),
                    load: app_state::LoadState::Idle,
                    progress_override: None,
                    prefer_select_name: None,
                    top_index: 0,
                    container_root: None,
                    dir_token: 0,
                    history_back: Vec::new(),
                    history_forward: Vec::new(),
                    inline_rename: None,
                    sort_mode: core::SortMode::Name,
                    sort_desc: false,
                    watching_archive: None,
                    index_last_seen: 0,
                    marked: std::collections::HashSet::new(),
                    parent_cache: Vec::new(),
                    listing_mtime: None,
                    folder_narrow: None,
                }],
                active_tab: 0,
                mode: app_state::PanelMode::Browser,
            },
            right_panel: app_state::PanelState {
                tabs: vec![app_state::BrowserState {
                    browser_mode: core::BrowserMode::Fs,
                    current_path: right_local.clone(),
                    selected_index: 0,
                    entries: Vec::new(),
                    load: app_state::LoadState::Idle,
                    progress_override: None,
                    prefer_select_name: None,
                    top_index: 0,
                    container_root: None,
                    dir_token: 0,
                    history_back: Vec::new(),
                    history_forward: Vec::new(),
                    inline_rename: None,
                    sort_mode: core::SortMode::Name,
                    sort_desc: false,
                    watching_archive: None,
                    index_last_seen: 0,
                    marked: std::collections::HashSet::new(),
                    parent_cache: Vec::new(),
                    listing_mtime: None,
                    folder_narrow: None,
                }],
                active_tab: 0,
                mode: app_state::PanelMode::Browser,
            },
            active_panel: core::ActivePanel::Left,
            allow_external_open: true,
            preview_return_focus: None,
            wake: Some(Arc::new({
                let proxy = self.proxy.clone();
                move || {
                    let _ = proxy.send_event(UserEvent::Wake);
                }
            })),
            preview_tx: preview_tx.clone(),
            preview_rx,
            preview_request_id: 0,
            io_tx,
            io_rx,
            io_cancel_tx,
            io_cancel_flag,
            io_in_flight: 0,
            io_batch_total: 0,
            io_verb: "Working",
            panel_split: 0.5,
            io_cancel_requested: false,
            transfer_progress: transfer_progress.clone(),
            dir_size_tx,
            dir_size_rx,
            dir_sizes: Default::default(),
            dir_size_pending: Default::default(),
            dir_size_partial: Default::default(),
            dir_size_gen,
            remote_dir_size_tx,
            remote_dir_size_rx,
            remote_dir_sizes: Default::default(),
            remote_dir_size_pending: Default::default(),
            remote_dir_size_gen,
            auto_size_queued: None,
            fs_last_selected_name: Default::default(),
            container_last_selected_name: Default::default(),
            container_dir_cache: Default::default(),
            archive_index: Default::default(),
            modal: None,
            theme: theme::Theme::dark(),
            theme_picker_selected: None,
            pending_collisions: Vec::new(),
            rename_input: None,
            rename_focus: false,
            edit_request_id: 0,
            edit_tx,
            edit_rx: edit_res_rx,
            search_query: String::new(),
            search_focus: false,
            search_case: core::SearchCase::Insensitive,
            search_mode: core::SearchMode::Name,
            search_results: Vec::new(),
            search_selected: 0,
            search_request_id: 0,
            search_cancel: Default::default(),
            search_target: None,
            search_status: app_state::SearchStatus::Idle,
            search_ui: app_state::SearchUiState::Closed,
            search_tx,
            search_rx,
            search_remote_host: None,
            refresh_tick: 0,
            gpu_info: {
                let backend = if cfg!(gles) {
                    "GLES"
                } else if cfg!(target_os = "macos") {
                    "Metal"
                } else {
                    "Vulkan"
                };
                let dev = context.device_information();
                format!("{} ({})", dev.device_name, backend)
            },
            error_log: Vec::new(),
            settings: loaded_settings,
            sftp_sessions: HashMap::new(),
            sftp_sessions_shared: sftp_sessions_shared.clone(),
            sftp_connect_rx: None,
            sftp_pending_nav: None,
            sftp_nav_queue: std::collections::VecDeque::new(),
            sftp_reveal_rx: None,
            ios_open_rx: None,
            ios_open_panel: None,
        };

        app.theme
            .load_external_from_dir(std::path::Path::new("./themes"));
        apply_theme_preference(&mut app.theme, &app.settings.theme);

        // Navigate each panel to its startup path (local or remote)
        for (path_str, panel, local_path) in [
            (left_start, core::ActivePanel::Left, left_local),
            (right_start, core::ActivePanel::Right, right_local),
        ] {
            match path_str.as_deref().and_then(parse_remote_path) {
                Some((host, rpath)) => navigate_sftp(
                    &mut app,
                    &host,
                    &rpath,
                    panel,
                    app_state::SftpNavIntent::Directory,
                ),
                None => load_fs_directory_async(&mut app, local_path, panel, None),
            }
        }

        let ui_cache = UiCache {
            left_rows: 10,
            right_rows: 10,
            scroll_mode: ScrollMode::Default,
            last_left_selected: 0,
            last_right_selected: 0,
            last_active_panel: core::ActivePanel::Left,
            last_left_dir_token: 0,
            last_right_dir_token: 0,
            pre_keyboard_left: 0,
            pre_keyboard_right: 0,
        };
        let image_cache = ImageCache {
            textures: HashMap::new(),
            animations: HashMap::new(),
            meta: HashMap::new(),
            failures: HashMap::new(),
            pending: HashSet::new(),
            refining: HashMap::new(),
            order: VecDeque::new(),
        };
        let highlight_cache = HashMap::new();
        let highlight_pending = HashSet::new();
        let (focus_tx, focus_rx) = mpsc::channel();

        self.runtime = Some(Runtime {
            window,
            window_id,
            context,
            surface,
            surface_config,
            surface_info,
            command_encoder,
            last_sync: None,
            pending_view: None,
            egui_ctx,
            egui_state,
            painter,
            size,
            app,
            ui_cache,
            image_cache,
            highlight_cache,
            highlight_pending,
            highlight_req_tx,
            highlight_res_rx,
            highlight_results: VecDeque::new(),
            image_req_tx,
            image_res_rx,
            image_pending: VecDeque::new(),
            needs_redraw: true,
            next_repaint: None,
            focus_tx,
            focus_rx,
            focus_inflight: false,
            focus_again: false,
        });
    }

    fn window_event(
        &mut self,
        event_loop: &winit::event_loop::ActiveEventLoop,
        window_id: winit::window::WindowId,
        event: winit::event::WindowEvent,
    ) {
        let runtime = match self.runtime.as_mut() {
            Some(runtime) if runtime.window_id == window_id => runtime,
            _ => return,
        };

        match event {
            winit::event::WindowEvent::RedrawRequested => {
                if runtime.size.width == 0 || runtime.size.height == 0 {
                    return;
                }
                let _frame = navigato_support::timer(navigato_support::Metric::Frame);
                let transfer_progress = runtime.app.transfer_progress.clone();
                let mut highlight_updated = false;
                let mut completed = 0usize;
                let mut local_refresh = false;
                let mut remote_hosts: Vec<String> = Vec::new();
                let mut io_errors: Vec<String> = Vec::new();
                while let Ok(result) = runtime.app.io_rx.try_recv() {
                    match result {
                        core::IOResult::Completed => local_refresh = true,
                        core::IOResult::CompletedRemote(host) => remote_hosts.push(host),
                        core::IOResult::CompletedMoved(host) => {
                            local_refresh = true;
                            remote_hosts.push(host);
                        }
                        core::IOResult::CompletedSilent => {}
                        core::IOResult::Error(msg) => {
                            local_refresh = true;
                            io_errors.push(msg);
                        }
                        core::IOResult::ErrorRemote(host, msg) => {
                            remote_hosts.push(host);
                            io_errors.push(msg);
                        }
                        core::IOResult::PermissionError { message, task } => {
                            local_refresh = true;
                            if fileman::elevate::elevation_available() {
                                runtime
                                    .app
                                    .open_modal(app_state::Modal::Elevation { message, task });
                            } else {
                                io_errors.push(message);
                            }
                        }
                    }
                    completed += 1;
                }
                if !io_errors.is_empty() {
                    runtime.app.record_error("io", io_errors.join("\n"));
                }
                if completed > 0 {
                    runtime.app.on_io_completed(completed);
                    if local_refresh {
                        refresh_local_panels(&mut runtime.app);
                    }
                    for host in &remote_hosts {
                        refresh_remote_panels(&mut runtime.app, host);
                    }
                }
                let _ = pump_async(&mut runtime.app);
                if poll_focus_mtime(runtime) {
                    let _ = pump_async(&mut runtime.app);
                }
                let mut decoded_images = Vec::new();
                while decoded_images.len() < MAX_IMAGE_UPLOADS_PER_FRAME {
                    if let Some(img) = runtime.image_pending.pop_front() {
                        decoded_images.push(img);
                        continue;
                    }
                    match runtime.image_res_rx.try_recv() {
                        Ok(img) => decoded_images.push(img),
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => break,
                    }
                }
                while let Some(res) = runtime.highlight_results.pop_front() {
                    runtime.highlight_cache.insert(res.key.clone(), res.job);
                    runtime.highlight_pending.remove(&res.key);
                    runtime.needs_redraw = true;
                    highlight_updated = true;
                }
                while let Ok(res) = runtime.highlight_res_rx.try_recv() {
                    runtime.highlight_cache.insert(res.key.clone(), res.job);
                    runtime.highlight_pending.remove(&res.key);
                    runtime.needs_redraw = true;
                    highlight_updated = true;
                }

                let mut raw_input = runtime.egui_state.take_egui_input(&runtime.window);
                // Save key events before stripping them from raw_input.
                // We handle all keyboard input ourselves; stripping prevents
                // egui's focus system from moving focus to sort controls etc.
                let key_events: Vec<egui::Event> = raw_input
                    .events
                    .iter()
                    .filter(|e| matches!(e, egui::Event::Key { .. }))
                    .cloned()
                    .collect();
                raw_input
                    .events
                    .retain(|e| !matches!(e, egui::Event::Key { .. }));
                let output = runtime.egui_ctx.run_ui(raw_input, |root_ui| {
                    let ctx = root_ui.ctx().clone();
                    // Inject key events back into InputState so our handler can read them
                    ctx.input_mut(|i| i.events.extend(key_events.iter().cloned()));
                    apply_theme(&ctx, &runtime.app.theme.colors());
                    let input = ctx.input(|i| i.clone());
                    runtime.ui_cache.snapshot_selection(&runtime.app);
                    input::handle_keyboard(&ctx, &input, &mut runtime.app, &mut runtime.ui_cache);
                    runtime.ui_cache.update_scroll_mode(&runtime.app);

                    // Defer results for keys whose current refining preview
                    // hasn't been shown long enough yet.
                    let now = std::time::Instant::now();
                    for decoded in decoded_images.drain(..) {
                        match decoded {
                            ImageResponse::Ok(ref inner)
                                if runtime.image_cache.refining.get(&inner.key).is_some_and(
                                    |t| now.duration_since(*t) < MIN_REFINING_DISPLAY,
                                ) =>
                            {
                                let elapsed = runtime.image_cache.refining[&inner.key].elapsed();
                                ctx.request_repaint_after(
                                    MIN_REFINING_DISPLAY.saturating_sub(elapsed),
                                );
                                runtime.image_pending.push_back(decoded);
                                continue;
                            }
                            ImageResponse::Ok(decoded) => {
                                let first_frame = match decoded.image {
                                    image_decode::DecodedImage::Static(image) => {
                                        runtime.image_cache.animations.remove(&decoded.key);
                                        image
                                    }
                                    image_decode::DecodedImage::Animated(gif_frames) => {
                                        let delays: Vec<u32> =
                                            gif_frames.iter().map(|f| f.delay_ms).collect();
                                        let total: u64 = delays.iter().map(|d| *d as u64).sum();
                                        let frames: Vec<egui::ColorImage> =
                                            gif_frames.into_iter().map(|f| f.image).collect();
                                        let first = frames[0].clone();
                                        runtime.image_cache.animations.insert(
                                            decoded.key.clone(),
                                            AnimationData {
                                                frames,
                                                delays,
                                                total_duration_ms: total.max(1),
                                            },
                                        );
                                        first
                                    }
                                };
                                let handle = ctx.load_texture(
                                    format!("preview:{}", decoded.key),
                                    first_frame,
                                    egui::TextureOptions::LINEAR,
                                );
                                if !runtime.image_cache.textures.contains_key(&decoded.key) {
                                    runtime.image_cache.order.push_back(decoded.key.clone());
                                }
                                runtime
                                    .image_cache
                                    .textures
                                    .insert(decoded.key.clone(), handle);
                                runtime
                                    .image_cache
                                    .meta
                                    .insert(decoded.key.clone(), decoded.meta);
                                runtime.image_cache.pending.remove(&decoded.key);
                                runtime.image_cache.failures.remove(&decoded.key);
                                if decoded.refining {
                                    runtime
                                        .image_cache
                                        .refining
                                        .entry(decoded.key.clone())
                                        .or_insert(now);
                                } else {
                                    runtime.image_cache.refining.remove(&decoded.key);
                                }
                                // Ensure deferred results get processed soon
                                if !runtime.image_pending.is_empty() {
                                    ctx.request_repaint_after(MIN_REFINING_DISPLAY);
                                }
                                while runtime.image_cache.order.len() > MAX_IMAGE_TEXTURES {
                                    if let Some(old) = runtime.image_cache.order.pop_front()
                                        && old != decoded.key
                                    {
                                        runtime.image_cache.textures.remove(&old);
                                        runtime.image_cache.meta.remove(&old);
                                        runtime.image_cache.failures.remove(&old);
                                        runtime.image_cache.animations.remove(&old);
                                        runtime.image_cache.refining.remove(&old);
                                    }
                                }
                            }
                            ImageResponse::Err { key, message } => {
                                runtime.image_cache.pending.remove(&key);
                                // Empty message = cancelled (stale skip), not a real failure.
                                if !message.is_empty() {
                                    runtime.image_cache.failures.insert(key, message);
                                }
                            }
                        }
                        runtime.needs_redraw = true;
                    }

                    runtime.app.refresh_tick = runtime.app.refresh_tick.wrapping_add(1);
                    ui::command_bar::draw_command_bar(
                        root_ui,
                        &runtime.app,
                        &runtime.app.theme.colors(),
                    );

                    egui::CentralPanel::default().show_inside(root_ui, |ui| {
                        let rect = ui.available_rect_before_wrap();
                        let spacing_x = ui.spacing().item_spacing.x;
                        let left_editing =
                            should_show_editor(&runtime.app, core::ActivePanel::Left);
                        let right_editing =
                            should_show_editor(&runtime.app, core::ActivePanel::Right);
                        let full_width = left_editing || right_editing;
                        let avail = (rect.width() - spacing_x).max(0.0);
                        // Left panel width from the split ratio, clamped so neither
                        // panel can be dragged unusably narrow.
                        let left_width = if full_width {
                            rect.width()
                        } else {
                            (avail * runtime.app.panel_split).clamp(avail * 0.15, avail * 0.85)
                        };
                        let right_width = if full_width {
                            rect.width()
                        } else {
                            (avail - left_width).max(0.0)
                        };
                        let left_rect = egui::Rect::from_min_size(
                            rect.min,
                            egui::Vec2::new(left_width, rect.height()),
                        );
                        let right_rect = egui::Rect::from_min_size(
                            rect.min
                                + egui::Vec2::new(
                                    if full_width {
                                        0.0
                                    } else {
                                        left_width + spacing_x
                                    },
                                    0.0,
                                ),
                            egui::Vec2::new(right_width, rect.height()),
                        );

                        if !right_editing {
                            ui.scope_builder(egui::UiBuilder::new().max_rect(left_rect), |ui| {
                                ui.shrink_clip_rect(left_rect);
                                if left_editing {
                                    let is_focused =
                                        runtime.app.active_panel == core::ActivePanel::Left;
                                    let theme = runtime.app.theme.clone();
                                    let panel = runtime.app.panel_mut(core::ActivePanel::Left);
                                    if let app_state::PanelMode::Edit(ref mut edit) = panel.mode {
                                        ui::editor::draw_editor(
                                            ui,
                                            ui::editor::EditorRender {
                                                theme: &theme,
                                                is_focused,
                                                edit,
                                                highlight_cache: &runtime.highlight_cache,
                                                highlight_pending: &mut runtime.highlight_pending,
                                                highlight_req_tx: &runtime.highlight_req_tx,
                                                available_height: rect.height(),
                                            },
                                        );
                                    }
                                } else if should_show_preview(&runtime.app, core::ActivePanel::Left)
                                {
                                    let is_focused =
                                        runtime.app.active_panel == core::ActivePanel::Left;
                                    let theme = runtime.app.theme.clone();
                                    let panel = runtime.app.panel_mut(core::ActivePanel::Left);
                                    if let app_state::PanelMode::Preview(ref mut preview) =
                                        panel.mode
                                    {
                                        ui::preview::draw_preview(
                                            ui,
                                            ui::preview::PreviewRender {
                                                theme: &theme,
                                                is_focused,
                                                preview,
                                                image_cache: &mut runtime.image_cache,
                                                image_req_tx: &runtime.image_req_tx,
                                                highlight_cache: &runtime.highlight_cache,
                                                highlight_pending: &mut runtime.highlight_pending,
                                                highlight_req_tx: &runtime.highlight_req_tx,
                                                transfer_progress: &transfer_progress,
                                                min_height: rect.height(),
                                            },
                                        );
                                    }
                                } else if let Some(_help) =
                                    runtime.app.help_panel(core::ActivePanel::Left)
                                {
                                    let is_focused =
                                        runtime.app.active_panel == core::ActivePanel::Left;
                                    let theme = runtime.app.theme.clone();
                                    let async_status = runtime.app.async_status();
                                    ui::help::draw_help(
                                        ui,
                                        &theme,
                                        is_focused,
                                        rect.height(),
                                        &async_status,
                                        &runtime.app.error_log,
                                    );
                                } else {
                                    runtime.ui_cache.left_rows = ui::panel::draw_panel(
                                        ui,
                                        &mut runtime.app,
                                        core::ActivePanel::Left,
                                        &mut runtime.image_cache,
                                        &runtime.image_req_tx,
                                        runtime.ui_cache.scroll_mode,
                                        rect.height(),
                                    );
                                }
                            });
                        }
                        if !left_editing {
                            ui.scope_builder(egui::UiBuilder::new().max_rect(right_rect), |ui| {
                                ui.shrink_clip_rect(right_rect);
                                if right_editing {
                                    let is_focused =
                                        runtime.app.active_panel == core::ActivePanel::Right;
                                    let theme = runtime.app.theme.clone();
                                    let panel = runtime.app.panel_mut(core::ActivePanel::Right);
                                    if let app_state::PanelMode::Edit(ref mut edit) = panel.mode {
                                        ui::editor::draw_editor(
                                            ui,
                                            ui::editor::EditorRender {
                                                theme: &theme,
                                                is_focused,
                                                edit,
                                                highlight_cache: &runtime.highlight_cache,
                                                highlight_pending: &mut runtime.highlight_pending,
                                                highlight_req_tx: &runtime.highlight_req_tx,
                                                available_height: rect.height(),
                                            },
                                        );
                                    }
                                } else if should_show_preview(
                                    &runtime.app,
                                    core::ActivePanel::Right,
                                ) {
                                    let is_focused =
                                        runtime.app.active_panel == core::ActivePanel::Right;
                                    let theme = runtime.app.theme.clone();
                                    let panel = runtime.app.panel_mut(core::ActivePanel::Right);
                                    if let app_state::PanelMode::Preview(ref mut preview) =
                                        panel.mode
                                    {
                                        ui::preview::draw_preview(
                                            ui,
                                            ui::preview::PreviewRender {
                                                theme: &theme,
                                                is_focused,
                                                preview,
                                                image_cache: &mut runtime.image_cache,
                                                image_req_tx: &runtime.image_req_tx,
                                                highlight_cache: &runtime.highlight_cache,
                                                highlight_pending: &mut runtime.highlight_pending,
                                                highlight_req_tx: &runtime.highlight_req_tx,
                                                transfer_progress: &transfer_progress,
                                                min_height: rect.height(),
                                            },
                                        );
                                    }
                                } else if let Some(_help) =
                                    runtime.app.help_panel(core::ActivePanel::Right)
                                {
                                    let is_focused =
                                        runtime.app.active_panel == core::ActivePanel::Right;
                                    let theme = runtime.app.theme.clone();
                                    let async_status = runtime.app.async_status();
                                    ui::help::draw_help(
                                        ui,
                                        &theme,
                                        is_focused,
                                        rect.height(),
                                        &async_status,
                                        &runtime.app.error_log,
                                    );
                                } else {
                                    runtime.ui_cache.right_rows = ui::panel::draw_panel(
                                        ui,
                                        &mut runtime.app,
                                        core::ActivePanel::Right,
                                        &mut runtime.image_cache,
                                        &runtime.image_req_tx,
                                        runtime.ui_cache.scroll_mode,
                                        rect.height(),
                                    );
                                }
                            });
                        }
                        if !full_width {
                            ui.painter().rect_filled(
                                egui::Rect::from_min_size(
                                    rect.min + egui::Vec2::new(left_width, 0.0),
                                    egui::Vec2::new(spacing_x, rect.height()),
                                ),
                                egui::CornerRadius::ZERO,
                                color32(runtime.app.theme.colors().divider),
                            );
                            // Draggable divider: widen the hit area beyond the thin
                            // painted line. Double-click restores the even split.
                            let hit = egui::Rect::from_min_size(
                                egui::pos2(rect.min.x + left_width - 3.0, rect.min.y),
                                egui::Vec2::new(spacing_x + 6.0, rect.height()),
                            );
                            let resp = ui.interact(
                                hit,
                                ui.id().with("panel_divider"),
                                egui::Sense::click_and_drag(),
                            );
                            if resp.hovered() || resp.dragged() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                            }
                            if resp.double_clicked() {
                                runtime.app.panel_split = 0.5;
                            } else if resp.dragged() && avail > 1.0 {
                                runtime.app.panel_split = (runtime.app.panel_split
                                    + resp.drag_delta().x / avail)
                                    .clamp(0.15, 0.85);
                            }
                        }
                    });

                    if runtime.app.theme_picker_open() {
                        ui::theme_picker::draw_theme_picker(&ctx, &mut runtime.app);
                    }
                    if runtime.app.settings_open() {
                        let outcome = {
                            let externals = runtime.app.theme.external.clone();
                            let theme_clone = runtime.app.theme.clone();
                            let draft = runtime.app.settings_draft_mut().unwrap();
                            ui::settings::draw_settings(&ctx, &theme_clone, &externals, draft)
                        };
                        match outcome {
                            ui::settings::SettingsOutcome::Save => {
                                ui::settings::save(&mut runtime.app);
                            }
                            ui::settings::SettingsOutcome::Cancel => {
                                ui::settings::cancel(&mut runtime.app);
                            }
                            ui::settings::SettingsOutcome::Stay => {}
                        }
                    }
                    if runtime.app.pending_op().is_some() {
                        ui::modals::draw_confirmation(&ctx, &mut runtime.app);
                    }
                    if let Some(edit) = runtime.app.edit_panel_mut()
                        && edit.confirm_discard
                    {
                        ui::modals::draw_discard_modal(&ctx, &mut runtime.app);
                    }
                    if runtime.app.props_dialog().is_some() {
                        ui::props_dialog::draw_props_modal(&ctx, &mut runtime.app);
                    }
                    if runtime.app.io_in_flight > 0 {
                        ui::modals::draw_progress_modal(&ctx, &runtime.app);
                    }
                    if runtime.app.quick_jump().is_some()
                        && let Some(result) =
                            ui::quick_jump::draw_quick_jump(&ctx, &mut runtime.app)
                    {
                        let active = runtime.app.active_panel;
                        runtime.app.close_quick_jump();
                        navigate_quick_jump(&mut runtime.app, result, active);
                    }
                    if let Some(host) = runtime.app.sftp_connecting().map(|s| s.to_string()) {
                        draw_connecting_modal(&ctx, &host);
                        ctx.request_repaint_after(std::time::Duration::from_millis(100));
                    }
                    if let Some(label) = runtime.app.opening_device().map(|s| s.to_string()) {
                        draw_opening_modal(&ctx, &label);
                        ctx.request_repaint_after(std::time::Duration::from_millis(100));
                    }
                    if let Some(msg) = runtime.app.elevation_message().map(|s| s.to_string()) {
                        match draw_elevation_modal(&ctx, &msg) {
                            Some(true) => {
                                if let Some((_, task)) = runtime.app.take_elevation() {
                                    runtime
                                        .app
                                        .enqueue_io(core::IOTask::Elevated(Box::new(task)));
                                }
                            }
                            Some(false) => {
                                runtime.app.close_modal();
                            }
                            None => {}
                        }
                    }
                    if let Some(msg) = runtime.app.error_message().map(|s| s.to_string())
                        && draw_error_modal(&ctx, &msg)
                    {
                        runtime.app.close_modal();
                    }
                    draw_async_indicator(&ctx, &runtime.app);
                });
                runtime
                    .egui_state
                    .handle_platform_output(&runtime.window, output.platform_output);
                for vo in output.viewport_output.values() {
                    if vo.repaint_delay.is_zero() {
                        runtime.needs_redraw = true;
                    } else if let Some(t) = std::time::Instant::now().checked_add(vo.repaint_delay)
                    {
                        runtime.next_repaint = Some(match runtime.next_repaint {
                            Some(prev) => prev.min(t),
                            None => t,
                        });
                    }
                }

                let paint_jobs = runtime
                    .egui_ctx
                    .tessellate(output.shapes, output.pixels_per_point);
                let screen_descriptor = be::ScreenDescriptor {
                    physical_size: (runtime.size.width, runtime.size.height),
                    scale_factor: runtime.window.scale_factor() as f32,
                };

                if let Err(error) = runtime.finish_frame() {
                    navigato_support::failure(navigato_support::Failure::FrameWait);
                    fatal_error_dialog("FileMan: GPU error", &error);
                    event_loop.exit();
                    return;
                }
                runtime.command_encoder.start();
                runtime.painter.update_textures(
                    &mut runtime.command_encoder,
                    &output.textures_delta,
                    &runtime.context,
                );

                let frame = runtime.surface.acquire_frame();
                runtime.command_encoder.init_texture(frame.texture());
                let view = runtime.context.create_texture_view(
                    frame.texture(),
                    bg::TextureViewDesc {
                        name: "surface",
                        format: runtime.surface_info.format,
                        dimension: bg::ViewDimension::D2,
                        subresources: &bg::TextureSubresources::default(),
                    },
                );

                let mut render = runtime.command_encoder.render(
                    "egui",
                    bg::RenderTargetSet {
                        colors: &[bg::RenderTarget {
                            view,
                            init_op: bg::InitOp::Clear(bg::TextureColor::TransparentBlack),
                            finish_op: bg::FinishOp::Store,
                        }],
                        depth_stencil: None,
                    },
                );
                runtime.painter.paint(
                    &mut render,
                    &paint_jobs,
                    &screen_descriptor,
                    &runtime.context,
                );
                drop(render);

                runtime.command_encoder.present(frame);
                let sync = runtime.context.submit(&mut runtime.command_encoder);
                runtime.last_sync = Some(sync.clone());
                runtime.painter.after_submit(&sync);
                runtime.pending_view = Some(view);
                if highlight_updated {
                    runtime.window.request_redraw();
                }
            }
            other => {
                if matches!(other, winit::event::WindowEvent::Focused(true)) {
                    note_window_focus(runtime);
                }
                let is_key_release = matches!(
                    other,
                    winit::event::WindowEvent::KeyboardInput { ref event, .. }
                        if event.state == winit::event::ElementState::Released
                );
                let event_response = runtime.egui_state.on_window_event(&runtime.window, &other);
                if event_response.repaint && !is_key_release {
                    runtime.needs_redraw = true;
                }
                if event_response.consumed {
                    runtime.needs_redraw = false;
                    if !is_key_release {
                        runtime.window.request_redraw();
                    }
                    return;
                }

                match other {
                    winit::event::WindowEvent::CloseRequested => {
                        if let Some(message) = runtime.app.quit_blocker() {
                            runtime.app.record_error("quit", message);
                            runtime.needs_redraw = true;
                            runtime.window.request_redraw();
                        } else {
                            event_loop.exit();
                        }
                    }
                    winit::event::WindowEvent::Resized(new_size) => {
                        runtime.size = new_size;
                        if new_size.width == 0 || new_size.height == 0 {
                            return;
                        }
                        if let Err(error) = runtime.finish_frame() {
                            navigato_support::failure(navigato_support::Failure::FrameWait);
                            fatal_error_dialog("FileMan: GPU error", &error);
                            event_loop.exit();
                            return;
                        }
                        runtime.surface_config.size = bg::Extent {
                            width: runtime.size.width.max(1),
                            height: runtime.size.height.max(1),
                            depth: 1,
                        };
                        runtime
                            .context
                            .reconfigure_surface(&mut runtime.surface, runtime.surface_config);
                        runtime.needs_redraw = true;
                    }
                    _ => {}
                }
            }
        }
    }

    fn user_event(&mut self, _event_loop: &winit::event_loop::ActiveEventLoop, _event: UserEvent) {
        if let Some(runtime) = self.runtime.as_mut() {
            runtime.needs_redraw = true;
            runtime.window.request_redraw();
        }
    }

    fn about_to_wait(&mut self, event_loop: &winit::event_loop::ActiveEventLoop) {
        event_loop.set_control_flow(winit::event_loop::ControlFlow::Wait);
        if let Some(runtime) = self.runtime.as_mut() {
            while let Ok(img) = runtime.image_res_rx.try_recv() {
                runtime.image_pending.push_back(img);
                runtime.needs_redraw = true;
            }
            while let Ok(res) = runtime.highlight_res_rx.try_recv() {
                runtime.highlight_results.push_back(res);
                runtime.needs_redraw = true;
            }
            if !runtime.highlight_results.is_empty() {
                runtime.window.request_redraw();
            }
            let listings_changed = poll_focus_mtime(runtime);
            if pump_async(&mut runtime.app) || listings_changed {
                runtime.needs_redraw = true;
            }
            if let Some(t) = runtime.next_repaint {
                if t <= std::time::Instant::now() {
                    runtime.next_repaint = None;
                    runtime.needs_redraw = true;
                } else {
                    event_loop.set_control_flow(winit::event_loop::ControlFlow::WaitUntil(t));
                }
            }
            if runtime.needs_redraw {
                runtime.window.request_redraw();
                runtime.needs_redraw = false;
            }
        }
    }

    fn exiting(&mut self, _event_loop: &winit::event_loop::ActiveEventLoop) {
        if let Some(mut runtime) = self.runtime.take() {
            runtime.shutdown();
        }
    }
}

#[derive(Default)]
struct CliArgs {
    snapshot: Option<PathBuf>,
    replay: Option<PathBuf>,
    /// First positional arg (left panel path, local or "host:path")
    left: Option<String>,
    /// Second positional arg (right panel path, local or "host:path")
    right: Option<String>,
}

/// Detect `host:path` format where the host part contains no slashes.
/// Returns `(host, path)` or `None` for local paths.
fn parse_remote_path(s: &str) -> Option<(String, String)> {
    let colon = s.find(':')?;
    if colon == 0 {
        return None;
    }
    let host = &s[..colon];
    let path = &s[colon + 1..];
    if host.contains('/') || host.contains('\\') {
        return None;
    }
    Some((host.to_string(), path.to_string()))
}

fn parse_cli_args() -> anyhow::Result<CliArgs> {
    let mut args = std::env::args().skip(1);
    let mut parsed = CliArgs::default();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                eprintln!("fileman - a two-panel file manager");
                eprintln!();
                eprintln!("Usage: fileman [OPTIONS] [LEFT] [RIGHT]");
                eprintln!();
                eprintln!("  LEFT/RIGHT: local path or host:path for remote (e.g. k6:/home/user)");
                eprintln!();
                eprintln!("Options:");
                eprintln!("  -h, --help         Show this help message");
                eprintln!("  --snapshot <PATH>   Render a snapshot to PNG");
                eprintln!("  --replay <PATH>     Replay an input recording");
                std::process::exit(0);
            }
            "--snapshot" => {
                parsed.snapshot = Some(
                    args.next()
                        .map(PathBuf::from)
                        .ok_or_else(|| anyhow::anyhow!("--snapshot requires a path"))?,
                );
            }
            "--replay" => {
                parsed.replay = Some(
                    args.next()
                        .map(PathBuf::from)
                        .ok_or_else(|| anyhow::anyhow!("--replay requires a path"))?,
                );
            }
            other if !other.starts_with('-') => {
                let slot = if parsed.left.is_none() {
                    &mut parsed.left
                } else {
                    &mut parsed.right
                };
                // Resolve relative local paths; leave remote "host:path" strings as-is
                let resolved = if parse_remote_path(other).is_none() {
                    let p = PathBuf::from(other);
                    let p = if p.is_relative() {
                        std::env::current_dir()?.join(p)
                    } else {
                        p
                    };
                    p.to_string_lossy().into_owned()
                } else {
                    other.to_string()
                };
                *slot = Some(resolved);
            }
            other => {
                anyhow::bail!("Unknown option: {other}\nRun with --help for usage.");
            }
        }
    }
    Ok(parsed)
}

struct UiRender<'a> {
    ui: &'a mut egui::Ui,
    app: &'a mut app_state::AppState,
    ui_cache: &'a mut UiCache,
    image_cache: &'a mut ImageCache,
    image_req_tx: &'a mpsc::Sender<ImageRequest>,
    highlight_cache: &'a HashMap<String, egui::text::LayoutJob>,
    highlight_pending: &'a mut HashSet<String>,
    highlight_req_tx: &'a mpsc::Sender<HighlightRequest>,
}

fn draw_root_ui(render: UiRender<'_>) {
    let UiRender {
        ui: root_ui,
        app,
        ui_cache,
        image_cache,
        image_req_tx,
        highlight_cache,
        highlight_pending,
        highlight_req_tx,
    } = render;
    let ctx = root_ui.ctx().clone();
    let transfer_progress = app.transfer_progress.clone();
    app.refresh_tick = app.refresh_tick.wrapping_add(1);
    apply_theme(&ctx, &app.theme.colors());
    ui::command_bar::draw_command_bar(root_ui, app, &app.theme.colors());
    egui::CentralPanel::default().show_inside(root_ui, |ui| {
        let rect = ui.available_rect_before_wrap();
        let spacing_x = ui.spacing().item_spacing.x;
        let left_editing = should_show_editor(app, core::ActivePanel::Left);
        let right_editing = should_show_editor(app, core::ActivePanel::Right);
        let full_width = left_editing || right_editing;
        let panel_width = if full_width {
            rect.width()
        } else {
            ((rect.width() - spacing_x) * 0.5).max(0.0)
        };
        let left_rect =
            egui::Rect::from_min_size(rect.min, egui::Vec2::new(panel_width, rect.height()));
        let right_rect = egui::Rect::from_min_size(
            rect.min
                + egui::Vec2::new(
                    if full_width {
                        0.0
                    } else {
                        panel_width + spacing_x
                    },
                    0.0,
                ),
            egui::Vec2::new(panel_width, rect.height()),
        );

        if !right_editing {
            ui_cache.left_rows = ui
                .scope_builder(egui::UiBuilder::new().max_rect(left_rect), |ui| {
                    ui.shrink_clip_rect(left_rect);
                    if left_editing {
                        let is_focused = app.active_panel == core::ActivePanel::Left;
                        let theme = app.theme.clone();
                        let panel = app.panel_mut(core::ActivePanel::Left);
                        if let app_state::PanelMode::Edit(ref mut edit) = panel.mode {
                            ui::editor::draw_editor(
                                ui,
                                ui::editor::EditorRender {
                                    theme: &theme,
                                    is_focused,
                                    edit,
                                    highlight_cache,
                                    highlight_pending,
                                    highlight_req_tx,
                                    available_height: rect.height(),
                                },
                            );
                        }
                        ui_cache.left_rows
                    } else if should_show_preview(app, core::ActivePanel::Left) {
                        let is_focused = app.active_panel == core::ActivePanel::Left;
                        let theme = app.theme.clone();
                        let panel = app.panel_mut(core::ActivePanel::Left);
                        if let app_state::PanelMode::Preview(ref mut preview) = panel.mode {
                            ui::preview::draw_preview(
                                ui,
                                ui::preview::PreviewRender {
                                    theme: &theme,
                                    is_focused,
                                    preview,
                                    image_cache,
                                    image_req_tx,
                                    highlight_cache,
                                    highlight_pending,
                                    highlight_req_tx,
                                    transfer_progress: &transfer_progress,
                                    min_height: rect.height(),
                                },
                            );
                        }
                        ui_cache.left_rows
                    } else if let Some(_help) = app.help_panel(core::ActivePanel::Left) {
                        let is_focused = app.active_panel == core::ActivePanel::Left;
                        let theme = app.theme.clone();
                        let async_status = app.async_status();
                        ui::help::draw_help(
                            ui,
                            &theme,
                            is_focused,
                            rect.height(),
                            &async_status,
                            &app.error_log,
                        );
                        ui_cache.left_rows
                    } else {
                        ui::panel::draw_panel(
                            ui,
                            app,
                            core::ActivePanel::Left,
                            image_cache,
                            image_req_tx,
                            ui_cache.scroll_mode,
                            rect.height(),
                        )
                    }
                })
                .inner;
        }
        if !left_editing {
            ui_cache.right_rows = ui
                .scope_builder(egui::UiBuilder::new().max_rect(right_rect), |ui| {
                    ui.shrink_clip_rect(right_rect);
                    if right_editing {
                        let is_focused = app.active_panel == core::ActivePanel::Right;
                        let theme = app.theme.clone();
                        let panel = app.panel_mut(core::ActivePanel::Right);
                        if let app_state::PanelMode::Edit(ref mut edit) = panel.mode {
                            ui::editor::draw_editor(
                                ui,
                                ui::editor::EditorRender {
                                    theme: &theme,
                                    is_focused,
                                    edit,
                                    highlight_cache,
                                    highlight_pending,
                                    highlight_req_tx,
                                    available_height: rect.height(),
                                },
                            );
                        }
                        ui_cache.right_rows
                    } else if should_show_preview(app, core::ActivePanel::Right) {
                        let is_focused = app.active_panel == core::ActivePanel::Right;
                        let theme = app.theme.clone();
                        let panel = app.panel_mut(core::ActivePanel::Right);
                        if let app_state::PanelMode::Preview(ref mut preview) = panel.mode {
                            ui::preview::draw_preview(
                                ui,
                                ui::preview::PreviewRender {
                                    theme: &theme,
                                    is_focused,
                                    preview,
                                    image_cache,
                                    image_req_tx,
                                    highlight_cache,
                                    highlight_pending,
                                    highlight_req_tx,
                                    transfer_progress: &transfer_progress,
                                    min_height: rect.height(),
                                },
                            );
                        }
                        ui_cache.right_rows
                    } else if let Some(_help) = app.help_panel(core::ActivePanel::Right) {
                        let is_focused = app.active_panel == core::ActivePanel::Right;
                        let theme = app.theme.clone();
                        let async_status = app.async_status();
                        ui::help::draw_help(
                            ui,
                            &theme,
                            is_focused,
                            rect.height(),
                            &async_status,
                            &app.error_log,
                        );
                        ui_cache.right_rows
                    } else {
                        ui::panel::draw_panel(
                            ui,
                            app,
                            core::ActivePanel::Right,
                            image_cache,
                            image_req_tx,
                            ui_cache.scroll_mode,
                            rect.height(),
                        )
                    }
                })
                .inner;
        }
        if !full_width {
            ui.painter().rect_filled(
                egui::Rect::from_min_size(
                    rect.min + egui::Vec2::new(panel_width, 0.0),
                    egui::Vec2::new(spacing_x, rect.height()),
                ),
                egui::CornerRadius::ZERO,
                color32(app.theme.colors().divider),
            );
        }
    });
    if app.settings_open() {
        let outcome = {
            let externals = app.theme.external.clone();
            let theme_clone = app.theme.clone();
            let draft = app.settings_draft_mut().unwrap();
            ui::settings::draw_settings(&ctx, &theme_clone, &externals, draft)
        };
        match outcome {
            ui::settings::SettingsOutcome::Save => ui::settings::save(app),
            ui::settings::SettingsOutcome::Cancel => ui::settings::cancel(app),
            ui::settings::SettingsOutcome::Stay => {}
        }
    }
    if app.pending_op().is_some() {
        ui::modals::draw_confirmation(&ctx, app);
    }
    if let Some(edit) = app.edit_panel_mut()
        && edit.confirm_discard
    {
        ui::modals::draw_discard_modal(&ctx, app);
    }
    if app.props_dialog().is_some() {
        ui::props_dialog::draw_props_modal(&ctx, app);
    }
    if app.io_in_flight > 0 {
        ui::modals::draw_progress_modal(&ctx, app);
    }
    if app.quick_jump().is_some()
        && let Some(result) = ui::quick_jump::draw_quick_jump(&ctx, app)
    {
        let active = app.active_panel;
        app.close_quick_jump();
        navigate_quick_jump(app, result, active);
    }

    // Animate loading indicators at ~3fps
    let any_loading = app.left_panel.browser().load.is_loading()
        || app.right_panel.browser().load.is_loading()
        || app.left_panel.browser().progress_override.is_some()
        || app.right_panel.browser().progress_override.is_some()
        || app
            .preview_panel()
            .is_some_and(|p| p.loading_since.is_some());
    if any_loading {
        ctx.request_repaint_after(std::time::Duration::from_millis(333));
    }
}

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_default_env()
        .filter_module("egui", log::LevelFilter::Warn)
        .filter_module("egui_winit", log::LevelFilter::Warn)
        .init();

    let args = parse_cli_args()?;
    if let Some(replay_path) = args.replay.as_ref() {
        return replay_runner::run_replay(replay_path, args.snapshot);
    }
    if let Some(snapshot_path) = args.snapshot {
        return replay_runner::run_snapshot(&snapshot_path);
    }

    let _support = navigato_support::init(
        fileman::SUPPORT,
        (!cfg!(debug_assertions))
            .then(|| navigato_support::state_directory(navigato_support::App::Fileman))
            .flatten(),
    );
    let event_loop = winit::event_loop::EventLoop::<UserEvent>::with_user_event().build()?;
    let proxy = event_loop.create_proxy();
    let mut app = App::new(proxy, args.left, args.right);
    event_loop
        .run_app(&mut app)
        .map_err(|e| anyhow::anyhow!(e))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote_browser(names: &[&str]) -> app_state::BrowserState {
        let entries = names
            .iter()
            .map(|name| core::DirEntry {
                name: (*name).to_string(),
                is_dir: false,
                is_symlink: false,
                link_target: None,
                location: core::EntryLocation::Remote {
                    host: "h".to_string(),
                    path: format!("/{name}"),
                },
                size: None,
                modified: None,
            })
            .collect();
        app_state::BrowserState {
            browser_mode: core::BrowserMode::Remote {
                host: "h".to_string(),
                path: "/dir".to_string(),
            },
            current_path: PathBuf::from("/sftp/h/dir"),
            selected_index: 1,
            entries,
            load: app_state::LoadState::Idle,
            progress_override: None,
            prefer_select_name: None,
            top_index: 0,
            container_root: None,
            dir_token: 0,
            history_back: Vec::new(),
            history_forward: Vec::new(),
            inline_rename: None,
            sort_mode: core::SortMode::Name,
            sort_desc: false,
            watching_archive: None,
            index_last_seen: 0,
            marked: std::collections::HashSet::new(),
            parent_cache: Vec::new(),
            listing_mtime: None,
            folder_narrow: None,
        }
    }

    #[test]
    fn hiding_dotfiles_keeps_dotdot_and_ordinary_names() {
        let mut browser = remote_browser(&["..", ".git", "src", ".hidden"]);
        let entries = browser.entries.clone();
        apply_dir_batch(&mut browser, core::DirBatch::Replace(entries), false);
        let names: Vec<&str> = browser
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, ["..", "src"]);
    }

    #[test]
    fn name_search_narrows_the_folder_and_escape_keeps_the_match() {
        let mut browser = remote_browser(&["..", "Documents", "Downloads", "readme"]);
        browser.selected_index = 0;
        publish_folder_narrow(&mut browser, "d");
        let names: Vec<&str> = browser
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, ["Documents", "Downloads"]);
        assert_eq!(browser.entries[browser.selected_index].name, "Documents");

        browser.selected_index = 1;
        publish_folder_narrow(&mut browser, "do");
        assert_eq!(browser.entries[browser.selected_index].name, "Downloads");

        publish_folder_narrow(&mut browser, "load");
        assert_eq!(browser.entries.len(), 1);
        assert_eq!(browser.entries[0].name, "Downloads");

        restore_folder_narrow(&mut browser);
        let names: Vec<&str> = browser
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, ["..", "Documents", "Downloads", "readme"]);
        assert_eq!(browser.entries[browser.selected_index].name, "Downloads");
    }

    // A dropped session must keep the last-known listing on screen so the user
    // isn't bounced to an error page mid-navigation; the auto-reconnect then
    // refreshes it in place.
    #[test]
    fn connection_error_preserves_the_listing() {
        let mut browser = remote_browser(&["a.txt", "b.txt", "c.txt"]);
        apply_dir_batch(
            &mut browser,
            core::DirBatch::ConnectionError("timed out".to_string()),
            true,
        );
        let names: Vec<&str> = browser.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["a.txt", "b.txt", "c.txt"]);
        assert!(!browser.load.is_loading());
    }

    #[test]
    fn directory_modified_stamps_the_listing_without_moving_the_cursor() {
        let mut browser = remote_browser(&["a.txt", "b.txt", "c.txt"]);
        let stamp = unix_secs_to_system_time(1_700_000_000);
        apply_dir_batch(&mut browser, core::DirBatch::DirectoryModified(stamp), true);
        assert_eq!(browser.listing_mtime, Some(stamp));
        assert_eq!(browser.selected_index, 1);
        assert_eq!(browser.entries.len(), 3);
    }

    #[test]
    fn sftp_listing_path_splits_host_and_directory() {
        let (host, path) = parse_sftp_listing_path(Path::new("/sftp/dev/home/user")).unwrap();
        assert_eq!(host, "dev");
        assert_eq!(path, "/home/user");
        let (host, path) = parse_sftp_listing_path(Path::new("/sftp/dev")).unwrap();
        assert_eq!(host, "dev");
        assert_eq!(path, "/");
        assert_eq!(remote_parent("/home/user/a.zip"), "/home/user");
        assert_eq!(remote_parent("/a.zip"), "/");
    }

    #[test]
    fn extension_sort_groups_by_suffix_and_keeps_the_parent_first() {
        fn named(name: &str, is_dir: bool) -> core::DirEntry {
            core::DirEntry {
                name: name.to_string(),
                is_dir,
                is_symlink: false,
                link_target: None,
                location: core::EntryLocation::Fs(PathBuf::from(name)),
                size: None,
                modified: None,
            }
        }
        let mut entries = vec![
            named("..", true),
            named("b.txt", false),
            named("a.zip", false),
            named("c.TXT", false),
            named("readme", false),
            named(".gitignore", false),
            named("dir.zip", true),
            named("folder", true),
        ];
        sort_entries(&mut entries, core::SortMode::Extension, false);
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "..",
                "folder",
                "dir.zip",
                ".gitignore",
                "readme",
                "b.txt",
                "c.TXT",
                "a.zip",
            ]
        );
    }

    #[test]
    fn a_newer_mtime_is_stale_and_a_missing_one_is_not() {
        let older = unix_secs_to_system_time(10);
        let newer = unix_secs_to_system_time(11);
        assert!(mtime_is_newer(older, Some(newer)));
        assert!(!mtime_is_newer(newer, Some(older)));
        assert!(!mtime_is_newer(older, Some(older)));
        assert!(!mtime_is_newer(older, None));
    }

    // A hard listing error (e.g. permission denied) is different: it replaces
    // the listing with a single error row, so the failure is visible.
    #[test]
    fn hard_error_replaces_the_listing() {
        let mut browser = remote_browser(&["a.txt", "b.txt"]);
        apply_dir_batch(
            &mut browser,
            core::DirBatch::Error("permission denied".to_string()),
            true,
        );
        assert!(
            browser
                .entries
                .iter()
                .any(|e| e.name == "permission denied")
        );
        assert!(!browser.entries.iter().any(|e| e.name == "a.txt"));
    }

    #[test]
    fn goto_file_opens_its_folder_and_selects_the_name() {
        assert_eq!(
            remote_file_location("/var/log/syslog").unwrap(),
            ("/var/log".to_string(), "syslog".to_string())
        );
        assert_eq!(
            remote_file_location("/syslog").unwrap(),
            ("/".to_string(), "syslog".to_string())
        );
        assert!(remote_file_location("/").is_none());

        assert_eq!(
            sftp_reveal_target("/var/log/syslog", Some(RemotePathKind::File)),
            ("/var/log".to_string(), Some("syslog".to_string()))
        );
        assert_eq!(
            sftp_reveal_target("/var/log", Some(RemotePathKind::Directory)),
            ("/var/log".to_string(), None)
        );
        // A failed stat lists the path so the error stays visible.
        assert_eq!(
            sftp_reveal_target("/var/log/syslog", None),
            ("/var/log/syslog".to_string(), None)
        );

        let dir = std::env::temp_dir().join(format!("fileman-goto-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("note.txt");
        fs::write(&file, b"x").unwrap();
        let (parent, name) = local_goto_target(&file).unwrap();
        assert_eq!(parent, dir);
        assert_eq!(name.as_deref(), Some("note.txt"));
        let (parent, name) = local_goto_target(&dir).unwrap();
        assert_eq!(parent, dir);
        assert!(name.is_none());
        assert!(local_goto_target(&dir.join("missing.txt")).is_none());
        #[cfg(unix)]
        {
            let link = dir.join("broken");
            std::os::unix::fs::symlink("missing-target", &link).unwrap();
            let (parent, name) = local_goto_target(&link).unwrap();
            assert_eq!(parent, dir);
            assert_eq!(name.as_deref(), Some("broken"));
        }
        let _ = fs::remove_dir_all(&dir);

        let mut browser = remote_browser(&["..", "a.txt", "b.txt"]);
        browser.selected_index = 0;
        assign_prefer_name(&mut browser, Some("b.txt".to_string()));
        assert_eq!(browser.entries[browser.selected_index].name, "b.txt");
        assert!(browser.prefer_select_name.is_none());
        assign_prefer_name(&mut browser, Some("later.txt".to_string()));
        assert_eq!(browser.prefer_select_name.as_deref(), Some("later.txt"));
    }
}
