//! Головне вікно rbroadcast: вкладки Мікрофон / Камера / Загальне, трей, згортання.

use std::sync::atomic::Ordering;
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use eframe::egui;
use rb_core::lin_to_db;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::config::{BgModeCfg, Config, GameMode};
use crate::engine::Engine;

#[derive(Default, Clone)]
struct Devices {
    inputs: Vec<String>,
    outputs: Vec<String>,
    cameras: Vec<String>,
}

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Mic,
    Camera,
    General,
}

enum TrayMsg {
    Menu(tray_icon::menu::MenuId),
    Show,
}

struct TrayItems {
    _tray: TrayIcon,
    show: MenuItem,
    denoise: CheckMenuItem,
    video: CheckMenuItem,
    quit: MenuItem,
}

pub fn run(model: Option<std::path::PathBuf>, minimized: bool, instance: Option<crate::instance::Instance>) -> Result<()> {
    let cfg = Config::load();
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("rbroadcast")
            .with_inner_size([1280.0, 760.0])
            .with_min_inner_size([900.0, 560.0])
            .with_icon(egui::IconData { rgba: icon_rgba(64), width: 64, height: 64 })
            .with_visible(!minimized),
        ..Default::default()
    };
    eframe::run_native(
        "rbroadcast",
        opts,
        Box::new(move |cc| {
            apply_theme(&cc.egui_ctx);
            let (tx, rx) = channel();
            // Події трею приходять з іншого потоку; будимо egui, навіть коли вікно сховане.
            let ctx = cc.egui_ctx.clone();
            let tx_m = tx.clone();
            MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e: MenuEvent| {
                let _ = tx_m.send(TrayMsg::Menu(e.id));
                ctx.request_repaint();
            })));
            // Повторний запуск програми (ярлик) — показуємо вже запущене вікно.
            if let Some(inst) = &instance {
                let (ctx, tx) = (cc.egui_ctx.clone(), tx.clone());
                inst.on_show(move || {
                    let _ = tx.send(TrayMsg::Show);
                    ctx.request_repaint();
                });
            }
            let ctx = cc.egui_ctx.clone();
            TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
                if matches!(e, TrayIconEvent::DoubleClick { .. }) {
                    let _ = tx.send(TrayMsg::Show);
                    ctx.request_repaint();
                }
            }));
            Ok(Box::new(App::new(cfg, model, minimized, rx, instance)?))
        }),
    )
    .map_err(|e| anyhow::anyhow!("вікно: {e}"))
}

struct App {
    cfg: Config,
    saved: Config,
    dirty_at: Option<Instant>,
    engine: Engine,
    tab: Tab,
    visible: bool,
    quitting: bool,
    tray: Option<TrayItems>,
    tray_rx: Receiver<TrayMsg>,
    devices: Arc<Mutex<Devices>>,
    autostart: bool,
    tex: Option<egui::TextureHandle>,
    tex_gen: u64,
    status: String,
    /// Результат встановлення віртуальної камери (виконується у фоні — чекає на UAC).
    install_rx: Option<Receiver<String>>,
    shown_at: Option<Instant>,
    started: Instant,
    meter_in: Meter,
    meter_out: Meter,
    proc: crate::perf::ProcStats,
    _instance: Option<crate::instance::Instance>,
}

/// Значок програми (той самий дизайн, що й assets\rbroadcast.ico): зелене коло з темним
/// «об'єктивом». Згладжування країв — через покриття пікселя.
fn icon_rgba(n: usize) -> Vec<u8> {
    let mut rgba = vec![0u8; n * n * 4];
    let c = (n as f32 - 1.0) / 2.0;
    let (outer, inner) = (n as f32 * 0.47, n as f32 * 0.20);
    for y in 0..n {
        for x in 0..n {
            let r = ((x as f32 - c).powi(2) + (y as f32 - c).powi(2)).sqrt();
            let i = (y * n + x) * 4;
            let a_out = (outer - r + 0.5).clamp(0.0, 1.0);
            let t = (inner - r + 0.5).clamp(0.0, 1.0); // 1 = всередині об'єктива
            let col = |g: f32, d: f32| (g * (1.0 - t) + d * t) as u8;
            rgba[i] = col(60.0, 20.0);
            rgba[i + 1] = col(200.0, 30.0);
            rgba[i + 2] = col(120.0, 25.0);
            rgba[i + 3] = (a_out * 255.0) as u8;
        }
    }
    rgba
}

// ---------------- оформлення ----------------

const ACCENT: egui::Color32 = egui::Color32::from_rgb(60, 200, 120);
const GOOD: egui::Color32 = egui::Color32::from_rgb(90, 210, 130);
const INFO: egui::Color32 = egui::Color32::from_rgb(120, 170, 230);
const WARN: egui::Color32 = egui::Color32::from_rgb(230, 180, 60);
const BAD: egui::Color32 = egui::Color32::from_rgb(230, 90, 80);

/// Темна тема з зеленим акцентом (колір значка), заокругленими елементами і просторішими відступами.
fn apply_theme(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.panel_fill = egui::Color32::from_rgb(22, 25, 28);
    v.window_fill = v.panel_fill;
    v.faint_bg_color = egui::Color32::from_rgb(31, 35, 39);
    v.extreme_bg_color = egui::Color32::from_rgb(14, 16, 18);
    v.selection.bg_fill = egui::Color32::from_rgb(34, 110, 70);
    v.selection.stroke.color = ACCENT;
    v.hyperlink_color = ACCENT;
    for w in [&mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active, &mut v.widgets.open] {
        w.corner_radius = egui::CornerRadius::same(6);
    }
    v.widgets.hovered.bg_stroke.color = ACCENT.gamma_multiply(0.6);
    v.widgets.active.bg_fill = egui::Color32::from_rgb(34, 110, 70);
    ctx.set_visuals(v);
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 7.0);
        s.spacing.button_padding = egui::vec2(10.0, 5.0);
        s.spacing.slider_width = 260.0;
    });
}

/// Картка-секція з заголовком.
fn card(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::group(ui.style())
        .fill(ui.visuals().faint_bg_color)
        .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(44, 50, 56)))
        .corner_radius(10)
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(egui::RichText::new(title).strong().size(15.0).color(ACCENT));
            ui.add_space(4.0);
            add(ui);
        });
    ui.add_space(8.0);
}

/// Маленька кольорова «плашка» стану.
fn pill(ui: &mut egui::Ui, text: &str, color: egui::Color32) {
    egui::Frame::new()
        .fill(color.gamma_multiply(0.18))
        .corner_radius(8)
        .inner_margin(egui::Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.add(egui::Label::new(egui::RichText::new(text).small().color(color)).extend());
        });
}

/// Метр рівня зі згладжуванням і утриманням піка.
#[derive(Default)]
struct Meter {
    db: f32,
    peak_db: f32,
    peak_age: f32,
}

impl Meter {
    fn update(&mut self, db: f32, dt: f32) {
        let db = db.max(-60.0);
        self.db = if db > self.db { db } else { (self.db - 20.0 * dt).max(db) };
        self.peak_age += dt;
        if db >= self.peak_db || self.peak_age > 1.5 {
            self.peak_db = db;
            self.peak_age = 0.0;
        }
    }
}

/// Смуга рівня -60..0 dB: зелена / жовта (від -12) / червона (від -3) зона, риска піка.
fn level_meter(ui: &mut egui::Ui, label: &str, m: &Meter) {
    ui.horizontal(|ui| {
        ui.add_sized([48.0, 16.0], egui::Label::new(label));
        let w = (ui.available_width() - 70.0).max(120.0);
        let (rect, _) = ui.allocate_exact_size(egui::vec2(w, 14.0), egui::Sense::hover());
        let p = ui.painter();
        p.rect_filled(rect, 4, ui.visuals().extreme_bg_color);
        let x = |db: f32| rect.left() + rect.width() * ((db + 60.0) / 60.0).clamp(0.0, 1.0);
        let lvl = x(m.db);
        for (from, to, col) in [(-60.0, -12.0, GOOD), (-12.0, -3.0, WARN), (-3.0, 0.0, BAD)] {
            let (a, b) = (x(from), x(to).min(lvl));
            if b > a {
                let r = egui::Rect::from_min_max(egui::pos2(a, rect.top()), egui::pos2(b, rect.bottom()));
                p.rect_filled(r, 3, col);
            }
        }
        let px = x(m.peak_db);
        p.line_segment([egui::pos2(px, rect.top()), egui::pos2(px, rect.bottom())], egui::Stroke::new(2.0, egui::Color32::WHITE));
        ui.label(egui::RichText::new(format!("{:>4.0} dB", m.db)).monospace().small());
    });
}

/// Готові стилі голосу.
#[derive(Clone, Copy, PartialEq)]
enum VoicePreset {
    Studio,
    Warm,
    Natural,
}

impl VoicePreset {
    const ALL: [Self; 3] = [Self::Studio, Self::Warm, Self::Natural];

    fn label(self) -> &'static str {
        match self {
            Self::Studio => "Студія",
            Self::Warm => "Тепло й м'яко",
            Self::Natural => "Природно",
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Self::Studio => "Як студійний конденсаторний мікрофон: відкритий верх, розбірливість, рівна гучність",
            Self::Warm => "Оксамитовий, приглушений верх — як радіоведучий пізно ввечері",
            Self::Natural => "Мінімум забарвлення — голос максимально схожий на справжній",
        }
    }

    /// (природність, бархатність, теплота, м'якість, розбірливість, повітря, де-есер)
    fn values(self) -> [f32; 7] {
        let d = crate::config::AudioCfg::default();
        match self {
            Self::Studio => [d.natural, d.velvet, d.warmth, d.soft, d.presence, d.air, d.deess],
            Self::Warm => [0.33, 0.7, 2.5, 2.5, 0.2, 0.5, 0.4],
            Self::Natural => [0.45, 0.15, 0.5, 0.0, 0.3, 1.5, 0.35],
        }
    }

    fn apply(self, a: &mut crate::config::AudioCfg) {
        let v = self.values();
        (a.natural, a.velvet, a.warmth, a.soft, a.presence, a.air, a.deess) = (v[0], v[1], v[2], v[3], v[4], v[5], v[6]);
        a.compressor = true;
        a.leveler = true;
    }

    fn matches(self, a: &crate::config::AudioCfg) -> bool {
        let cur = [a.natural, a.velvet, a.warmth, a.soft, a.presence, a.air, a.deess];
        cur.iter().zip(self.values()).all(|(x, y)| (x - y).abs() < 0.01)
    }
}

fn tray_icon_image() -> Icon {
    Icon::from_rgba(icon_rgba(32), 32, 32).expect("icon")
}

fn build_tray(cfg: &Config) -> Result<TrayItems> {
    let show = MenuItem::new("Показати вікно", true, None);
    let denoise = CheckMenuItem::new("Шумодав мікрофона", true, cfg.audio.denoise, None);
    let video = CheckMenuItem::new("Камера та ефекти", true, cfg.video.enabled, None);
    let quit = MenuItem::new("Вийти", true, None);
    let menu = Menu::new();
    menu.append_items(&[&show, &PredefinedMenuItem::separator(), &denoise, &video, &PredefinedMenuItem::separator(), &quit])?;
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("rbroadcast")
        .with_icon(tray_icon_image())
        .build()?;
    Ok(TrayItems { _tray: tray, show, denoise, video, quit })
}

fn refresh_devices(devices: Arc<Mutex<Devices>>) {
    std::thread::spawn(move || {
        let _ = rb_video::mf_init();
        let d = Devices {
            inputs: rb_audio::devices::list_devices(rb_audio::Direction::Capture).unwrap_or_default(),
            outputs: rb_audio::devices::list_devices(rb_audio::Direction::Render).unwrap_or_default(),
            cameras: rb_video::list_cameras().map(|v| v.into_iter().map(|c| c.name).collect()).unwrap_or_default(),
        };
        *devices.lock().unwrap() = d;
    });
}

impl App {
    fn new(
        cfg: Config,
        model: Option<std::path::PathBuf>,
        minimized: bool,
        tray_rx: Receiver<TrayMsg>,
        instance: Option<crate::instance::Instance>,
    ) -> Result<Self> {
        let mut engine = Engine::new(model);
        // Спершу визначаємо, чи є глядач (запуск у треї — ні), щоб камера навіть не вмикалась.
        engine.tick(&cfg, !minimized);
        engine.apply(&cfg);
        let tray = match build_tray(&cfg) {
            Ok(t) => Some(t),
            Err(e) => {
                log::warn!("трей: {e:#}");
                None
            }
        };
        let devices = Arc::new(Mutex::new(Devices::default()));
        refresh_devices(devices.clone());
        Ok(Self {
            saved: cfg.clone(),
            cfg,
            dirty_at: None,
            engine,
            tab: Tab::Camera,
            visible: !minimized,
            quitting: false,
            tray,
            tray_rx,
            devices,
            autostart: crate::autostart::is_enabled(),
            tex: None,
            tex_gen: 0,
            status: String::new(),
            install_rx: None,
            shown_at: None,
            started: Instant::now(),
            meter_in: Meter::default(),
            meter_out: Meter::default(),
            proc: Default::default(),
            _instance: instance,
        })
    }

    fn set_visible(&mut self, ctx: &egui::Context, v: bool) {
        self.visible = v;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(v));
        if v {
            self.shown_at = Some(Instant::now());
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
    }

    fn handle_tray(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.tray_rx.try_recv() {
            match msg {
                TrayMsg::Show => self.set_visible(ctx, true),
                TrayMsg::Menu(id) => {
                    let Some(t) = &self.tray else { continue };
                    if id == *t.show.id() {
                        self.set_visible(ctx, true);
                    } else if id == *t.denoise.id() {
                        self.cfg.audio.denoise = t.denoise.is_checked();
                    } else if id == *t.video.id() {
                        self.cfg.video.enabled = t.video.is_checked();
                    } else if id == *t.quit.id() {
                        self.quitting = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            }
        }
    }

    /// Застосовує зміни одразу, а зберігає на диск із затримкою (щоб не писати на кожен рух повзунка).
    fn sync_config(&mut self) {
        if self.cfg != self.saved {
            self.engine.apply(&self.cfg);
            if let Some(t) = &self.tray {
                t.denoise.set_checked(self.cfg.audio.denoise);
                t.video.set_checked(self.cfg.video.enabled);
            }
            self.saved = self.cfg.clone();
            self.dirty_at = Some(Instant::now());
        }
        if self.dirty_at.is_some_and(|t| t.elapsed() > Duration::from_millis(800)) {
            self.dirty_at = None;
            if let Err(e) = self.cfg.save() {
                self.status = format!("Не вдалося зберегти налаштування: {e:#}");
            }
        }
    }

    fn upload_preview(&mut self, ctx: &egui::Context) {
        let gen = self.engine.program_out.generation();
        if gen == self.tex_gen {
            return;
        }
        self.tex_gen = gen;
        let Some(f) = self.engine.program_out.latest() else { return };
        // Прев'ю у вікні займає ~900 px завширшки — 1080p зменшуємо вдвічі (середнє 2×2) одразу
        // з перестановкою BGRA→RGBA за один прохід: у 4 рази менше даних для текстури на GPU.
        let (fw, fh) = (f.width as usize, f.height as usize);
        let k = if fw > 1280 { 2 } else { 1 };
        let (w, h) = (fw / k, fh / k);
        let mut px = vec![egui::Color32::BLACK; w * h];
        {
            px.chunks_mut(w).enumerate().for_each(|(y, row)| {
                for (x, out) in row.iter_mut().enumerate() {
                    let mut acc = [0u32; 3];
                    for dy in 0..k {
                        let i = ((y * k + dy) * fw + x * k) * 4;
                        for dx in 0..k {
                            let p = &f.data[i + dx * 4..i + dx * 4 + 3];
                            acc[0] += p[2] as u32;
                            acc[1] += p[1] as u32;
                            acc[2] += p[0] as u32;
                        }
                    }
                    let n = (k * k) as u32;
                    *out = egui::Color32::from_rgb((acc[0] / n) as u8, (acc[1] / n) as u8, (acc[2] / n) as u8);
                }
            });
        }
        let img = egui::ColorImage::new([w, h], px);
        match &mut self.tex {
            Some(t) => t.set(img, egui::TextureOptions::LINEAR),
            None => self.tex = Some(ctx.load_texture("preview", img, egui::TextureOptions::LINEAR)),
        }
    }

    /// Діагностика: RB_SCREENSHOT=шлях.png [RB_TAB=mic|camera|general] — через 8 с зберегти
    /// знімок власного вікна і вийти. Потрібно для перевірки інтерфейсу без участі людини.
    fn debug_screenshot(&mut self, ctx: &egui::Context) {
        let Some(path) = std::env::var_os("RB_SCREENSHOT") else { return };
        static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        static REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let start = *START.get_or_init(|| {
            self.tab = match std::env::var("RB_TAB").as_deref() {
                Ok("mic") => Tab::Mic,
                Ok("general") => Tab::General,
                _ => Tab::Camera,
            };
            Instant::now()
        });
        static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if start.elapsed() > Duration::from_secs(8) && !REQUESTED.swap(true, Ordering::SeqCst) {
            let c = ctx.clone();
            ctx.request_screenshot(move |img| {
                let [w, h] = img.size;
                let bytes: Vec<u8> = img.pixels.iter().flat_map(|c| c.to_array()).collect();
                if let Ok(f) = std::fs::File::create(&path) {
                    let mut enc = png::Encoder::new(std::io::BufWriter::new(f), w as u32, h as u32);
                    enc.set_color(png::ColorType::Rgba);
                    enc.set_depth(png::BitDepth::Eight);
                    if let Ok(mut wr) = enc.write_header() {
                        let _ = wr.write_image_data(&bytes);
                    }
                }
                DONE.store(true, Ordering::SeqCst);
                c.request_repaint();
            });
        }
        if DONE.load(Ordering::SeqCst) {
            self.quitting = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    // ---------------- вкладки ----------------

    fn mic_tab(&mut self, ui: &mut egui::Ui) {
        let devs = self.devices.lock().unwrap().clone();
        // Метри: швидка атака, плавне падіння (~20 dB/с) і утримання піка — читаються спокійно.
        let c = self.engine.audio_ctl.clone();
        let dt = ui.input(|i| i.stable_dt).min(0.1);
        self.meter_in.update(lin_to_db(c.input_peak.load()), dt);
        self.meter_out.update(lin_to_db(c.output_peak.load()), dt);

        ui.columns(2, |cols| {
            // ---- ліва колонка: пристрої, рівні, стиль голосу ----
            let ui = &mut cols[0];
            let a = &mut self.cfg.audio;
            card(ui, "Пристрої", |ui| {
                ui.checkbox(&mut a.enabled, "Обробка мікрофона увімкнена");
                ui.add_space(4.0);
                egui::Grid::new("mic_dev").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                    ui.label("Мікрофон");
                    let cur = a.input.clone().unwrap_or_else(|| "Авто (справжній мікрофон)".into());
                    egui::ComboBox::from_id_salt("in").width(300.0).selected_text(cur).show_ui(ui, |ui| {
                        ui.selectable_value(&mut a.input, None, "Авто (справжній мікрофон)");
                        for d in devs.inputs.iter().filter(|d| !d.contains("CABLE")) {
                            ui.selectable_value(&mut a.input, Some(d.clone()), d);
                        }
                    });
                    ui.end_row();
                    ui.label("Вихід");
                    egui::ComboBox::from_id_salt("out").width(300.0).selected_text(a.output.clone()).show_ui(ui, |ui| {
                        for d in &devs.outputs {
                            ui.selectable_value(&mut a.output, d.clone(), d);
                        }
                    });
                    ui.end_row();
                });
                ui.label(
                    egui::RichText::new("У Discord / OBS обери мікрофон «CABLE Output (VB-Audio Virtual Cable)».")
                        .small()
                        .weak(),
                );
            });

            card(ui, "Рівні", |ui| {
                level_meter(ui, "Вхід", &self.meter_in);
                level_meter(ui, "Вихід", &self.meter_out);
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    let speech = c.speech.load(Ordering::Relaxed);
                    let col = if speech { GOOD } else { ui.visuals().weak_text_color() };
                    pill(ui, if speech { "мова" } else { "тиша" }, col);
                    pill(ui, &format!("ніс −{:.1} dB", c.nasal_cut_db.load()), INFO);
                    pill(ui, &format!("с/ш −{:.1} dB", c.deess_cut_db.load()), INFO);
                    pill(ui, &format!("вирівнювач {:+.1} dB", c.leveler_gain_db.load()), INFO);
                });
                ui.label(
                    egui::RichText::new(format!(
                        "шумодав {:.1} мс / 10 мс · SNR {:.0} dB · недобори {}",
                        c.dsp_time_us.load() / 1000.0,
                        c.lsnr_db.load(),
                        c.underruns.load(Ordering::Relaxed)
                    ))
                    .small()
                    .weak(),
                );
                ui.add_space(4.0);
                if ui
                    .button("Зберегти останні 30 с звуку")
                    .on_hover_text(
                        "Якщо голос щойно спотворився — натисни. Збережуться два файли: сирий мікрофон і готовий                          вихід. Спотворення вже в мікрофоні — винен мікрофон/USB, лише у виході — програма.",
                    )
                    .clicked()
                {
                    let dir = crate::config::path().with_file_name("diag");
                    let secs = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs());
                    self.status = match rb_audio::diag::save(&c, &dir, &format!("voice_{secs}")) {
                        Ok((mic, _)) => {
                            log::info!("діагностика звуку збережена: {}", mic.display());
                            format!("Збережено в {}", dir.display())
                        }
                        Err(e) => format!("Не вдалося зберегти: {e:#}"),
                    };
                }
            });

            card(ui, "Стиль голосу", |ui| {
                ui.horizontal_wrapped(|ui| {
                    for p in VoicePreset::ALL {
                        let active = p.matches(a);
                        if ui.add(egui::Button::new(p.label()).selected(active)).on_hover_text(p.hint()).clicked() {
                            p.apply(a);
                        }
                    }
                });
            });

            // ---- права колонка: шумодав і студійний ланцюг ----
            let ui = &mut cols[1];
            let a = &mut self.cfg.audio;
            card(ui, "Шумодав · DeepFilterNet3", |ui| {
                ui.checkbox(&mut a.denoise, "Увімкнено");
                ui.add_enabled_ui(a.denoise, |ui| {
                    ui.add(egui::Slider::new(&mut a.strength, 10.0..=100.0).text("сила придушення, dB"));
                    ui.add(egui::Slider::new(&mut a.natural, 0.0..=1.0).text("природність голосу"));
                });
                ui.checkbox(&mut a.highpass, "фільтр гулу (80 Гц)");
            });
            card(ui, "Тембр", |ui| {
                ui.add(egui::Slider::new(&mut a.presence, 0.0..=1.0).text("розбірливість (5 кГц)"));
                ui.add(egui::Slider::new(&mut a.air, -3.0..=8.0).text("повітря (12 кГц), dB"));
                ui.add(egui::Slider::new(&mut a.warmth, -3.0..=6.0).text("теплота, dB"));
                ui.add(egui::Slider::new(&mut a.velvet, 0.0..=1.0).text("бархатність"));
                ui.add(egui::Slider::new(&mut a.soft, -3.0..=8.0).text("м'якість, dB"));
                ui.add(egui::Slider::new(&mut a.nasal, 0.0..=1.0).text("менше носового гудіння"));
                ui.add(egui::Slider::new(&mut a.deess, 0.0..=1.0).text("де-есер (с/ш)"));
            });
            card(ui, "Динаміка", |ui| {
                ui.horizontal(|ui| {
                    ui.checkbox(&mut a.leveler, "вирівнювач гучності");
                    ui.checkbox(&mut a.compressor, "компресор");
                });
                ui.add(egui::Slider::new(&mut a.gain, -12.0..=18.0).text("гучність, dB"));
            });
        });
    }

    fn camera_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let devs = self.devices.lock().unwrap().clone();
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                ui.set_width(340.0);
                ui.spacing_mut().slider_width = 170.0;
                let v = &mut self.cfg.video;
                card(ui, "Камера", |ui| {
                    ui.checkbox(&mut v.enabled, "Увімкнена");
                    let cur = v.camera.clone().unwrap_or_else(|| "Перша знайдена".into());
                    egui::ComboBox::from_id_salt("cam").width(250.0).selected_text(cur).show_ui(ui, |ui| {
                        ui.selectable_value(&mut v.camera, None, "Перша знайдена");
                        for d in devs.cameras.iter().filter(|d| !d.contains("rbroadcast")) {
                            ui.selectable_value(&mut v.camera, Some(d.clone()), d);
                        }
                    });
                    ui.checkbox(&mut v.vcam, format!("Віртуальна камера «{}»", rb_vcam::CAMERA_NAME));
                    ui.horizontal(|ui| {
                        ui.label("Відзеркалити:");
                        ui.toggle_value(&mut v.mirror_h, "по горизонталі");
                        ui.toggle_value(&mut v.mirror_v, "по вертикалі");
                    });
                    ui.checkbox(&mut v.auto_frame, "Автозум — кадр стежить за обличчям")
                        .on_hover_text("Плавно наближає й веде кадр за тобою (до ×2). Працює на тій самій нейромережі, що й фон.");
                });
                card(ui, "Фон", |ui| {
                ui.horizontal_wrapped(|ui| {
                    for (m, t) in [
                        (BgModeCfg::Off, "Без ефекту"),
                        (BgModeCfg::Blur, "Розмиття"),
                        (BgModeCfg::Remove, "Видалення"),
                        (BgModeCfg::Replace, "Заміна"),
                    ] {
                        ui.selectable_value(&mut v.mode, m, t);
                    }
                });
                ui.add_space(6.0);
                match v.mode {
                    BgModeCfg::Blur => {
                        ui.add(egui::Slider::new(&mut v.blur, 0.0..=1.0).text("сила"));
                    }
                    BgModeCfg::Remove => {
                        ui.horizontal(|ui| {
                            ui.label("колір");
                            ui.color_edit_button_srgb(&mut v.remove_color);
                        });
                    }
                    BgModeCfg::Replace => {
                        if ui.button("Вибрати картинку…").clicked() {
                            if let Some(p) = rfd::FileDialog::new()
                                .add_filter("Зображення", &["png", "jpg", "jpeg"])
                                .pick_file()
                            {
                                v.bg_image = Some(p);
                            }
                        }
                        if let Some(p) = &v.bg_image {
                            ui.label(egui::RichText::new(p.display().to_string()).small().weak());
                        }
                    }
                    BgModeCfg::Off => {}
                }
                if v.mode != BgModeCfg::Off {
                    ui.add(egui::Slider::new(&mut v.edge_soften, 0.0..=1.0).text("м'якість краю"));
                }
                });

                let e = &self.engine;
                let light = e.is_light(&self.cfg);
                card(ui, "Стан", |ui| {
                    if let Some(cap) = &e.cap {
                        ui.label(egui::RichText::new(cap.stats.mode.lock().unwrap().as_str()).small().weak());
                    }
                    // Плашки — фіксованими рядками (не horizontal_wrapped): Frame у wrapped-розкладці
                    // не переноситься, а вилазить за 340 px і розширює колонку — тоді
                    // прев'ю праворуч «стрибає» щоразу, як змінюється ширина цифр.
                    ui.horizontal(|ui| {
                        if let Some(cap) = &e.cap {
                            pill(ui, &format!("камера {:.0} fps", cap.stats.fps.load()), INFO);
                        }
                        if let Some(fx) = &e.fx {
                            pill(ui, &format!("ефект {:.0} fps", fx.stats.fps.load()), INFO);
                        }
                    });
                    ui.horizontal(|ui| {
                        if let Some(fx) = &e.fx {
                            pill(ui, &format!("мережа {:.1} мс", fx.stats.infer_ms.load()), INFO);
                        }
                        if let (Some(f), true) = (e.program_out.latest(), e.cap.is_some()) {
                            pill(ui, &format!("затримка {:.0} мс", f.captured_at.elapsed().as_secs_f32() * 1000.0), INFO);
                        }
                    });
                    if e.is_paused() {
                        pill(ui, "пауза — ніхто не дивиться", WARN);
                    }
                    if light {
                        pill(ui, "ігровий режим: полегшено", WARN);
                    }
                    if let Some(cap) = &e.cap {
                        let problem = cap.stats.problem.lock().unwrap().clone();
                        if !problem.is_empty() {
                            let text = if problem.contains("не знайдено") {
                                "Windows не бачить камеру — перепідключи USB-кабель (програма підхопить її сама)".to_owned()
                            } else {
                                problem
                            };
                            ui.label(egui::RichText::new(text).small().color(BAD));
                        }
                        if ui
                            .button("Перезапустити камеру")
                            .on_hover_text("Перевідкрити веб-камеру, якщо картинка зависла або зникла")
                            .clicked()
                        {
                            cap.restart();
                        }
                    }
                    if let Some(vc) = &e.vcam {
                        let st = vc.state();
                        let col = match st {
                            crate::vcam::VcamState::Streaming => GOOD,
                            crate::vcam::VcamState::Error | crate::vcam::VcamState::NotInstalled => BAD,
                            _ => INFO,
                        };
                        ui.horizontal(|ui| {
                            ui.label("віртуальна камера:");
                            pill(ui, st.label(), col);
                        });
                    }
                });
            });
            ui.vertical(|ui| {
                if self.cfg.video.enabled {
                    self.upload_preview(ctx);
                }
                match (&self.tex, self.cfg.video.enabled) {
                    (Some(t), true) => {
                        let avail = ui.available_size() - egui::vec2(8.0, 8.0);
                        let [w, h] = t.size();
                        let scale = (avail.x / w as f32).min(avail.y / h as f32);
                        ui.add(
                            egui::Image::new((t.id(), egui::vec2(w as f32 * scale, h as f32 * scale)))
                                .corner_radius(10),
                        );
                    }
                    (_, false) => {
                        ui.label("Камера вимкнена — веб-камера і GPU вільні.");
                    }
                    _ => {
                        ui.label("Очікую кадри…");
                    }
                }
            });
        });
    }

    fn general_tab(&mut self, ui: &mut egui::Ui) {
        ui.columns(2, |cols| {
            let ui = &mut cols[0];
            card(ui, "Запуск і трей", |ui| {
                if ui.checkbox(&mut self.autostart, "Запускати разом з Windows (у треї)").changed() {
                    if let Err(e) = crate::autostart::set(self.autostart) {
                        self.status = format!("Автозапуск: {e:#}");
                        self.autostart = crate::autostart::is_enabled();
                    }
                }
                ui.checkbox(&mut self.cfg.general.close_to_tray, "Закриття вікна ховає програму в трей");
                ui.checkbox(&mut self.cfg.general.minimize_to_tray, "Згортання вікна ховає програму в трей");
            });
            card(ui, "Ігровий режим", |ui| {
                let g = &mut self.cfg.general.game_mode;
                ui.radio_value(g, GameMode::Auto, "Авто — полегшувати, коли гра навантажує відеокарту");
                ui.radio_value(g, GameMode::On, "Завжди легкий (менше навантаження на GPU)");
                ui.radio_value(g, GameMode::Off, "Завжди повна якість");
            });
            card(ui, "Синхронізація звуку з відео", |ui| {
                let ac = &self.engine.audio_ctl;
                ui.checkbox(&mut self.cfg.general.av_sync, "Авто — затримувати звук під відео віртуальної камери");
                ui.add(
                    egui::Slider::new(&mut self.cfg.general.av_offset_ms, -200.0..=300.0)
                        .step_by(5.0)
                        .suffix(" мс")
                        .text("поправка"),
                );
                ui.label(
                    egui::RichText::new("Додатна поправка — звук пізніше. Підбери, якщо в трансляції губи все ще не збігаються.")
                        .small()
                        .weak(),
                );
                let v = ac.video_latency_ms.load();
                let text = if v > 0.0 {
                    format!(
                        "відео {:.0} мс · звук {:.0} мс · додано до звуку {:.0} мс",
                        v,
                        ac.audio_latency_ms.load(),
                        ac.sync_delay_ms.load()
                    )
                } else {
                    format!("камеру ніхто не дивиться · звук {:.0} мс", ac.audio_latency_ms.load())
                };
                ui.label(egui::RichText::new(text).small());
            });

            let ui = &mut cols[1];
            let p = &self.proc;
            let gpu = self.engine.game.util();
            let ac = &self.engine.audio_ctl;
            card(ui, "Навантаження на комп'ютер", |ui| {
                egui::Grid::new("perf").num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
                    let col = |v: f32, warn: f32, bad: f32| if v >= bad { BAD } else if v >= warn { WARN } else { GOOD };
                    ui.label("Процесор (rbroadcast)");
                    ui.colored_label(
                        col(p.cpu_total_pct, 5.0, 12.0),
                        format!("{:.1}% усього · {:.0}% одного ядра", p.cpu_total_pct, p.cpu_core_pct),
                    );
                    ui.end_row();
                    ui.label("Пам'ять");
                    ui.label(format!("{:.0} МБ", p.mem_mb));
                    ui.end_row();
                    ui.label("Відеокарта (уся система)");
                    match gpu {
                        Some(u) => ui.colored_label(col(u as f32, 70.0, 88.0), format!("{u}%")),
                        None => ui.label(egui::RichText::new("NVML недоступний — «Авто» не працює").weak()),
                    };
                    ui.end_row();
                    ui.label("Шумодав");
                    ui.label(format!("{:.1} мс на 10 мс звуку", ac.dsp_time_us.load() / 1000.0));
                    ui.end_row();
                });
                ui.label(
                    egui::RichText::new("Коли вікно сховане і камеру ніхто не дивиться, відео стає на паузу.")
                        .small()
                        .weak(),
                );
            });
            card(ui, "Віртуальна камера", |ui| {
        if let Some(msg) = self.install_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.status = msg;
            self.install_rx = None;
        }
        if rb_vcam::is_registered() {
            ui.label("встановлена в системі");
        } else if self.install_rx.is_some() {
            ui.label("встановлення… (підтверди запит Windows)");
        } else {
            ui.label("не встановлена");
            if ui.button("Встановити (потрібні права адміністратора)").clicked() {
                // У фоні: вікно не «зависає», поки відкритий запит UAC.
                let (tx, rx) = channel();
                let ctx = ui.ctx().clone();
                std::thread::spawn(move || {
                    let msg = match crate::vcam::install() {
                        Ok(()) => "Віртуальну камеру встановлено. Перезапусти rbroadcast.".into(),
                        Err(e) => format!("Встановлення: {e:#}"),
                    };
                    let _ = tx.send(msg);
                    ctx.request_repaint();
                });
                self.install_rx = Some(rx);
            }
        }
            });
            ui.label(egui::RichText::new(format!("Налаштування: {}", crate::config::path().display())).small().weak());
        });
    }
}

impl eframe::App for App {
    /// Викликається і коли вікно сховане (трей) — тут вся логіка, яка не малює.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_tray(ctx);
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting && self.cfg.general.close_to_tray && self.tray.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.set_visible(ctx, false);
        }
        if self.quitting || ctx.input(|i| i.viewport().close_requested()) {
            let _ = self.cfg.save();
        }
        // Запуск у треї (--minimized): eframe після першого кадру сам робить вікно видимим
        // (його ViewportInfo::visible() не знає про сховане вікно). Перші секунди тримаємо схованим.
        if !self.visible && !self.quitting && self.started.elapsed() < Duration::from_secs(5) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        // Одразу після показу Windows ще може повідомляти «згорнуте» — даємо вікну розгорнутись.
        let settled = self.shown_at.is_none_or(|t| t.elapsed() > Duration::from_millis(700));
        if minimized && settled && self.visible && self.cfg.general.minimize_to_tray && self.tray.is_some() {
            // Кнопка «згорнути» — ховаємо з панелі задач у трей (як NVIDIA Broadcast).
            self.set_visible(ctx, false);
        }
        // Згорнуте на панель задач вікно теж нічого не показує — як і сховане в трей.
        let shown = self.visible && !minimized;
        self.engine.tick(&self.cfg, shown);
        if shown {
            self.proc.tick();
        }
        self.sync_config();
        // Невидиме вікно прокидається рідко (лише для трею й збереження).
        // 30 кадрів/с вистачає: камера дає 30 fps, метри плавні — удвічі менше роботи GPU, ніж 60.
        ctx.request_repaint_after(Duration::from_millis(if shown { 33 } else { 250 }));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.debug_screenshot(&ctx);
        // Єдиний фон для всіх вкладок.
        ui.painter().rect_filled(ui.max_rect().expand(16.0), 0.0, ui.visuals().panel_fill);
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            // Логотип: те саме зелене коло з «об'єктивом», що й значок.
            let (r, _) = ui.allocate_exact_size(egui::vec2(22.0, 22.0), egui::Sense::hover());
            ui.painter().circle_filled(r.center(), 10.0, ACCENT);
            ui.painter().circle_filled(r.center(), 4.5, egui::Color32::from_rgb(20, 30, 25));
            ui.label(egui::RichText::new("rbroadcast").strong().size(18.0));
            ui.add_space(16.0);
            for (t, name) in [(Tab::Mic, "Мікрофон"), (Tab::Camera, "Камера"), (Tab::General, "Загальне")] {
                let text = egui::RichText::new(name).size(15.0);
                if ui.add(egui::Button::new(text).selected(self.tab == t).min_size(egui::vec2(96.0, 28.0))).clicked() {
                    self.tab = t;
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(8.0);
                let off = ui.visuals().weak_text_color();
                let (c, t) = if self.engine.cap.is_some() { (GOOD, "камера працює") } else { (off, "камера вимкнена") };
                pill(ui, t, c);
                let (c, t) = if self.engine.audio_running() { (GOOD, "мікрофон працює") } else { (off, "мікрофон вимкнений") };
                pill(ui, t, c);
            });
        });
        ui.add_space(4.0);
        ui.separator();
        ui.add_space(4.0);
        match self.tab {
            Tab::Mic => {
                egui::ScrollArea::vertical().show(ui, |ui| self.mic_tab(ui));
            }
            Tab::Camera => self.camera_tab(ui, &ctx),
            Tab::General => {
                egui::ScrollArea::vertical().show(ui, |ui| self.general_tab(ui));
            }
        }
        if !self.status.is_empty() || !self.engine.errors.is_empty() {
            ui.separator();
            if !self.status.is_empty() {
                ui.label(&self.status);
            }
            for e in &self.engine.errors {
                ui.colored_label(BAD, e);
            }
        }
    }
}
