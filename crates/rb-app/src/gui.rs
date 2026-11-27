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
    rgba: Vec<u8>,
    status: String,
    /// Результат встановлення віртуальної камери (виконується у фоні — чекає на UAC).
    install_rx: Option<Receiver<String>>,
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
            rgba: Vec::new(),
            status: String::new(),
            install_rx: None,
            _instance: instance,
        })
    }

    fn set_visible(&mut self, ctx: &egui::Context, v: bool) {
        self.visible = v;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(v));
        if v {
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
        self.rgba.clear();
        self.rgba.extend_from_slice(&f.data);
        for px in self.rgba.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        let img = egui::ColorImage::from_rgba_unmultiplied([f.width as usize, f.height as usize], &self.rgba);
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
        let a = &mut self.cfg.audio;
        ui.checkbox(&mut a.enabled, "Обробка мікрофона увімкнена");
        ui.add_space(6.0);
        egui::Grid::new("mic_dev").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
            ui.label("Мікрофон");
            let cur = a.input.clone().unwrap_or_else(|| "Авто (справжній мікрофон)".into());
            egui::ComboBox::from_id_salt("in").width(360.0).selected_text(cur).show_ui(ui, |ui| {
                ui.selectable_value(&mut a.input, None, "Авто (справжній мікрофон)");
                for d in devs.inputs.iter().filter(|d| !d.contains("CABLE")) {
                    ui.selectable_value(&mut a.input, Some(d.clone()), d);
                }
            });
            ui.end_row();
            ui.label("Вихід (віртуальний мікрофон)");
            egui::ComboBox::from_id_salt("out").width(360.0).selected_text(a.output.clone()).show_ui(ui, |ui| {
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

        ui.add_space(10.0);
        let c = &self.engine.audio_ctl;
        let meter = |ui: &mut egui::Ui, label: &str, lin: f32| {
            let db = lin_to_db(lin);
            let frac = ((db + 60.0) / 60.0).clamp(0.0, 1.0);
            ui.horizontal(|ui| {
                ui.add_sized([60.0, 16.0], egui::Label::new(label));
                ui.add(egui::ProgressBar::new(frac).desired_width(300.0).text(format!("{db:.0} dB")));
            });
        };
        meter(ui, "Вхід", c.input_peak.load());
        meter(ui, "Вихід", c.output_peak.load());
        ui.label(
            egui::RichText::new(format!(
                "шумодав {:.1} мс / 10 мс · носове гудіння −{:.1} dB · недобори {}",
                c.dsp_time_us.load() / 1000.0,
                c.nasal_cut_db.load(),
                c.underruns.load(Ordering::Relaxed)
            ))
            .small()
            .weak(),
        );

        ui.add_space(10.0);
        ui.separator();
        let a = &mut self.cfg.audio;
        ui.checkbox(&mut a.denoise, "Шумодав (DeepFilterNet3)");
        ui.add_enabled_ui(a.denoise, |ui| {
            ui.add(egui::Slider::new(&mut a.strength, 10.0..=100.0).text("сила придушення, dB"));
            ui.add(egui::Slider::new(&mut a.natural, 0.0..=1.0).text("природність голосу"));
        });
        ui.add_space(6.0);
        ui.label(egui::RichText::new("Голос").strong());
        ui.add(egui::Slider::new(&mut a.velvet, 0.0..=1.0).text("бархатність"));
        ui.add(egui::Slider::new(&mut a.nasal, 0.0..=1.0).text("менше носового гудіння"));
        ui.add(egui::Slider::new(&mut a.warmth, -3.0..=6.0).text("теплота, dB"));
        ui.add(egui::Slider::new(&mut a.soft, -3.0..=8.0).text("м'якість, dB"));
        ui.add(egui::Slider::new(&mut a.gain, -12.0..=18.0).text("гучність, dB"));
        ui.horizontal(|ui| {
            ui.checkbox(&mut a.compressor, "компресор");
            ui.checkbox(&mut a.highpass, "фільтр гулу (80 Гц)");
        });
        if ui.button("Скинути голос до стандартних").clicked() {
            let d = crate::config::AudioCfg::default();
            let a = &mut self.cfg.audio;
            (a.strength, a.natural, a.velvet, a.nasal, a.warmth, a.soft, a.gain) =
                (d.strength, d.natural, d.velvet, d.nasal, d.warmth, d.soft, d.gain);
        }
    }

    fn camera_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let devs = self.devices.lock().unwrap().clone();
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                ui.set_width(270.0);
                let v = &mut self.cfg.video;
                ui.checkbox(&mut v.enabled, "Камера увімкнена");
                let cur = v.camera.clone().unwrap_or_else(|| "Перша знайдена".into());
                egui::ComboBox::from_id_salt("cam").width(250.0).selected_text(cur).show_ui(ui, |ui| {
                    ui.selectable_value(&mut v.camera, None, "Перша знайдена");
                    for d in devs.cameras.iter().filter(|d| !d.contains("rbroadcast")) {
                        ui.selectable_value(&mut v.camera, Some(d.clone()), d);
                    }
                });
                ui.add_space(10.0);
                ui.label(egui::RichText::new("Фон").strong());
                ui.radio_value(&mut v.mode, BgModeCfg::Off, "Без ефекту");
                ui.radio_value(&mut v.mode, BgModeCfg::Blur, "Розмиття");
                ui.radio_value(&mut v.mode, BgModeCfg::Remove, "Видалення");
                ui.radio_value(&mut v.mode, BgModeCfg::Replace, "Заміна");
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
                ui.add_space(10.0);
                ui.checkbox(&mut v.vcam, format!("Віртуальна камера «{}»", rb_vcam::CAMERA_NAME));

                ui.add_space(12.0);
                ui.separator();
                let e = &self.engine;
                if let Some(cap) = &e.cap {
                    ui.label(egui::RichText::new(cap.stats.mode.lock().unwrap().as_str()).small());
                    ui.label(format!("камера {:.0} fps", cap.stats.fps.load()));
                }
                if let Some(fx) = &e.fx {
                    let st = &fx.stats;
                    ui.label(format!("ефект {:.0} fps · мережа {:.1} мс", st.fps.load(), st.infer_ms.load()));
                }
                if let Some(f) = e.program_out.latest() {
                    if e.cap.is_some() {
                        ui.label(format!("затримка {:.0} мс", f.captured_at.elapsed().as_secs_f32() * 1000.0));
                    }
                }
                if let Some(vc) = &e.vcam {
                    ui.label(format!("віртуальна камера: {}", vc.state().label()));
                }
                if self.engine.is_light(&self.cfg) {
                    ui.colored_label(egui::Color32::from_rgb(230, 180, 60), "ігровий режим: полегшена обробка");
                }
            });
            ui.separator();
            ui.vertical(|ui| {
                if self.cfg.video.enabled {
                    self.upload_preview(ctx);
                }
                match (&self.tex, self.cfg.video.enabled) {
                    (Some(t), true) => {
                        let avail = ui.available_size();
                        let [w, h] = t.size();
                        let scale = (avail.x / w as f32).min(avail.y / h as f32);
                        ui.image((t.id(), egui::vec2(w as f32 * scale, h as f32 * scale)));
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
        if ui.checkbox(&mut self.autostart, "Запускати разом з Windows (у треї)").changed() {
            if let Err(e) = crate::autostart::set(self.autostart) {
                self.status = format!("Автозапуск: {e:#}");
                self.autostart = crate::autostart::is_enabled();
            }
        }
        ui.checkbox(&mut self.cfg.general.close_to_tray, "Закриття вікна ховає програму в трей");
        ui.add_space(10.0);
        ui.label(egui::RichText::new("Ігровий режим").strong());
        let g = &mut self.cfg.general.game_mode;
        ui.radio_value(g, GameMode::Auto, "Авто — полегшувати, коли гра навантажує відеокарту");
        ui.radio_value(g, GameMode::On, "Завжди легкий (менше навантаження на GPU)");
        ui.radio_value(g, GameMode::Off, "Завжди повна якість");
        match self.engine.game.util() {
            Some(u) => ui.label(format!("завантаження GPU зараз: {u}%")),
            None => ui.label(egui::RichText::new("NVML недоступний — «Авто» не працює").weak()),
        };
        ui.add_space(10.0);
        ui.label(egui::RichText::new("Віртуальна камера").strong());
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
        ui.add_space(10.0);
        ui.label(egui::RichText::new(format!("Налаштування: {}", crate::config::path().display())).small().weak());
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
        // Згорнуте на панель задач вікно теж нічого не показує — як і сховане в трей.
        let shown = self.visible && !ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        self.engine.tick(&self.cfg, shown);
        self.sync_config();
        // Невидиме вікно прокидається рідко (лише для трею й збереження).
        ctx.request_repaint_after(Duration::from_millis(if shown { 16 } else { 500 }));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.debug_screenshot(&ctx);
        // Єдиний фон для всіх вкладок і ширші повзунки.
        ui.painter().rect_filled(ui.max_rect().expand(16.0), 0.0, ui.visuals().panel_fill);
        ui.style_mut().spacing.slider_width = 280.0;
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.tab, Tab::Mic, "  Мікрофон  ");
            ui.selectable_value(&mut self.tab, Tab::Camera, "  Камера  ");
            ui.selectable_value(&mut self.tab, Tab::General, "  Загальне  ");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(12.0);
                let on = egui::Color32::from_rgb(90, 200, 120);
                let off = ui.visuals().weak_text_color();
                let (c, t) = if self.engine.cap.is_some() { (on, "камера: працює") } else { (off, "камера: вимкнена") };
                ui.colored_label(c, t);
                ui.separator();
                let (c, t) = if self.engine.audio_running() { (on, "мікрофон: працює") } else { (off, "мікрофон: вимкнений") };
                ui.colored_label(c, t);
            });
        });
        ui.separator();
        match self.tab {
            Tab::Mic => {
                egui::ScrollArea::vertical().show(ui, |ui| self.mic_tab(ui));
            }
            Tab::Camera => self.camera_tab(ui, &ctx),
            Tab::General => self.general_tab(ui),
        }
        if !self.status.is_empty() || !self.engine.errors.is_empty() {
            ui.separator();
            if !self.status.is_empty() {
                ui.label(&self.status);
            }
            for e in &self.engine.errors {
                ui.colored_label(egui::Color32::from_rgb(230, 90, 80), e);
            }
        }
    }
}
