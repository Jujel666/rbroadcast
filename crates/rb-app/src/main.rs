//! rbroadcast: головне вікно (egui), трей, оркестрація пайплайнів + діагностичні CLI-команди.

// Release-збірка — GUI-програма без чорного вікна консолі. Якщо exe запущено з терміналу
// з командою (`rbroadcast vcam status`), підключаємось до консолі батьківського процесу.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::io::Write;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use clap::{Parser, Subcommand};
use rb_audio::{devices, AudioConfig, AudioControls, AudioPipeline, Direction};
use rb_core::lin_to_db;

mod autostart;
mod config;
mod engine;
mod gamemode;
mod gui;
mod instance;
mod perf;
mod vcam;

#[derive(Parser)]
#[command(name = "rbroadcast", about = "Аналог NVIDIA Broadcast на Rust")]
struct Cli {
    /// Без команди (подвійний клік по exe) відкривається головне вікно.
    #[command(subcommand)]
    cmd: Option<Cmd>,
    /// Запуститись схованим у треї (для автозапуску)
    #[arg(long, global = true)]
    minimized: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Показати аудіопристрої
    Devices,
    /// Віртуальна камера: install | uninstall | status
    Vcam {
        #[arg(default_value = "status")]
        action: String,
    },
    /// Камера: перегляд, список режимів, знімок
    Camera {
        /// Частина назви камери
        #[arg(short, long)]
        camera: Option<String>,
        /// Показати камери та їх режими і вийти
        #[arg(long)]
        list: bool,
        /// Зберегти один кадр у PNG і вийти
        #[arg(long)]
        snapshot: Option<std::path::PathBuf>,
        #[arg(long, default_value_t = 1920)]
        width: u32,
        #[arg(long, default_value_t = 1080)]
        height: u32,
        #[arg(long, default_value_t = 30)]
        fps: u32,
        /// Працювати N секунд без вікна і вивести статистику (для перевірки)
        #[arg(long)]
        bench: Option<u64>,
        /// Ефект фону: off, blur, remove, replace
        #[arg(short, long, default_value = "blur")]
        effect: String,
        /// Сила розмиття 0..1
        #[arg(long, default_value_t = 0.6)]
        blur: f32,
        /// Картинка для заміни фону (PNG/JPG)
        #[arg(long)]
        bg_image: Option<std::path::PathBuf>,
        /// Шлях до ONNX-моделі RVM (за замовчуванням models\rvm_mobilenetv3_fp16.onnx)
        #[arg(long)]
        model: Option<std::path::PathBuf>,
        /// Рахувати нейромережу на CPU замість GPU
        #[arg(long)]
        cpu: bool,
        /// Не створювати віртуальну камеру
        #[arg(long)]
        no_vcam: bool,
    },
    /// Запустити шумодав мікрофона
    Audio {
        /// Частина назви мікрофона (за замовчуванням — системний)
        #[arg(short, long)]
        input: Option<String>,
        /// Частина назви виходу
        #[arg(short, long, default_value = "CABLE Input")]
        output: String,
        /// Сила придушення шуму, dB (100 = максимум)
        #[arg(short, long, default_value_t = 53.0)]
        strength: f32,
        /// Природність: скільки оригінального голосу повертати під час мови (0..1)
        #[arg(short, long, default_value_t = 0.33)]
        natural: f32,
        /// Бархатність голосу (0..1, 0 = вимк.)
        #[arg(short, long, default_value_t = 0.5)]
        velvet: f32,
        /// Придушення носового гудіння/гугнявості (0..1, 0 = вимк.)
        #[arg(long, default_value_t = 0.6)]
        nasal: f32,
        /// Теплота голосу, dB (підйом низу ~150 Гц)
        #[arg(long, default_value_t = 1.5, allow_hyphen_values = true)]
        warmth: f32,
        /// М'якість, dB (зрізання верху від ~6 кГц)
        #[arg(long, default_value_t = 0.5, allow_hyphen_values = true)]
        soft: f32,
        /// Вимкнути компресор
        #[arg(long)]
        no_comp: bool,
        /// Підсилення на виході, dB
        #[arg(short, long, default_value_t = 0.0)]
        gain: f32,
        /// Вимкнути шумодав (тільки HPF + лімітер) — для порівняння
        #[arg(long)]
        bypass: bool,
        /// Цільова затримка буфера, мс
        #[arg(long, default_value_t = 20.0)]
        latency: f32,
    },
}

fn main() {
    // Консоль батьківського процесу (запуск з терміналу): туди йдуть --help, помилки аргументів
    // і вивід CLI-команд.
    let has_console =
        unsafe { windows::Win32::System::Console::AttachConsole(windows::Win32::System::Console::ATTACH_PARENT_PROCESS) }
            .is_ok()
            || cfg!(debug_assertions);
    let cli = Cli::parse();
    let gui_mode = cli.cmd.is_none();
    // Головне вікно — лише одна копія; повторний запуск показує вже запущену.
    let instance = if gui_mode {
        match instance::acquire() {
            Some(i) => Some(i),
            None => return,
        }
    } else {
        None
    };

    // Журнал: CLI-команди — у консоль; головне вікно (і запуск без консолі) — у файл
    // %APPDATA%\rbroadcast\rbroadcast.log, щоб він не губився незалежно від способу запуску.
    let mut logger = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"));
    if (gui_mode && !cfg!(debug_assertions)) || !has_console {
        let path = config::path().with_file_name("rbroadcast.log");
        let _ = std::fs::create_dir_all(path.parent().unwrap_or(std::path::Path::new(".")));
        // Журнал попереднього запуску зберігаємо: після збою чи перезапуску в ньому причина.
        let _ = std::fs::rename(&path, path.with_extension("old.log"));
        if let Ok(f) = std::fs::File::create(&path) {
            logger.target(env_logger::Target::Pipe(Box::new(f)));
        }
    }
    logger.init();
    // Паніка в будь-якому потоці потрапляє в журнал (у GUI-програми немає консолі).
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        log::error!("паніка в потоці «{}»: {info}", thread.name().unwrap_or("?"));
        default_hook(info);
    }));
    opt_out_power_throttling();

    let result = match cli.cmd {
        None => gui::run(find_model("rvm_mobilenetv3_fp16.onnx").ok(), cli.minimized, instance),
        Some(cmd) => run(cmd),
    };
    if let Err(e) = result {
        log::error!("{e:#}");
        if gui_mode || !has_console {
            // Консолі немає — показуємо помилку вікном, щоб вона не зникла непомітно.
            let _ = rfd::MessageDialog::new()
                .set_title("rbroadcast — помилка")
                .set_description(format!("{e:#}"))
                .set_level(rfd::MessageLevel::Error)
                .show();
        } else {
            eprintln!("\nПомилка: {e:#}");
        }
        std::process::exit(1);
    }
}

fn run(cmd: Cmd) -> Result<()> {
    match cmd {
        Cmd::Camera {
            camera,
            list,
            snapshot,
            width,
            height,
            fps,
            bench,
            effect,
            blur,
            bg_image,
            model,
            cpu,
            no_vcam,
        } => {
            // COM у головному потоці не ініціалізуємо: вікну (winit) потрібен STA,
            // а потік захоплення камери сам ініціалізує MTA для себе.
            if list {
                rb_video::mf_init()?;
                for c in rb_video::list_cameras()? {
                    println!("[{}] {}", c.index, c.name);
                    if let Ok((_, modes)) = rb_video::camera_modes(Some(&c.name)) {
                        for m in modes {
                            println!("     {m}");
                        }
                    }
                }
                println!("DirectShow (Discord, Zoom, старі програми):");
                match rb_video::capture::list_dshow_cameras() {
                    Ok(v) => v.iter().for_each(|n| println!("  {n}")),
                    Err(e) => println!("  помилка: {e:#}"),
                }
                return Ok(());
            }
            let cap = rb_video::Capture::start(rb_video::CaptureConfig { camera, width, height, fps, start_paused: false })?;

            let settings = Arc::new(rb_video::EffectSettings::default());
            settings.set_mode(parse_mode(&effect)?);
            settings.blur.store(blur);
            if let Some(p) = &bg_image {
                *settings.replace_image.lock().unwrap() = Some(Arc::new(load_image(p)?));
            }
            let model = match model {
                Some(m) => m,
                None => find_model("rvm_mobilenetv3_fp16.onnx")?,
            };
            let device = if cpu { rb_video::Device::Cpu } else { rb_video::Device::Gpu };
            let fx = rb_video::EffectsPipeline::start(cap.frames.clone(), model, device, settings)?;

            if let Some(path) = snapshot {
                // Перші кадри після старту зазвичай темні (автоекспозиція ще підлаштовується),
                // а RVM потрібно кілька кадрів, щоб «розігріти» рекурентну пам'ять.
                let mut seq = 0;
                let t0 = std::time::Instant::now();
                let mut frame = None;
                while t0.elapsed() < Duration::from_secs(20) {
                    if let Some(f) = fx.output.wait_newer(seq, Duration::from_secs(2)) {
                        seq = f.seq;
                        if f.seq >= 60 {
                            frame = Some(f);
                            break;
                        }
                    }
                }
                let f = frame.ok_or_else(|| anyhow::anyhow!("немає оброблених кадрів"))?;
                save_png(&path, &f)?;
                println!("Збережено {} ({}x{})", path.display(), f.width, f.height);
                return Ok(());
            }
            let vcam = if no_vcam { None } else { Some(vcam::VcamOutput::start(fx.output.clone(), Arc::new(rb_core::AtomicF32::new(0.0)))) };
            if let Some(secs) = bench {
                std::thread::sleep(Duration::from_secs(secs));
                if let Some(v) = &vcam {
                    println!("віртуальна камера: {}", v.state().label());
                }
                println!(
                    "{} | камера {:.1} fps | ефект {:.1} fps | нейромережа {:.1} мс | кадр {:.1} мс | {}",
                    cap.stats.mode.lock().unwrap(),
                    cap.stats.fps.load(),
                    fx.stats.fps.load(),
                    fx.stats.infer_ms.load(),
                    fx.stats.total_ms.load(),
                    fx.stats.device.lock().unwrap(),
                );
                println!("  {}", fx.stats.breakdown.lock().unwrap());
                return Ok(());
            }
            // Без --bench/--snapshot відкриваємо головне вікно (воно бере налаштування з config.toml).
            drop(vcam);
            drop(fx);
            drop(cap);
            gui::run(find_model("rvm_mobilenetv3_fp16.onnx").ok(), false, None)?;
        }
        Cmd::Vcam { action } => match action.as_str() {
            "install" => vcam::install()?,
            "uninstall" => vcam::uninstall()?,
            _ => println!(
                "Віртуальна камера «{}»: {}",
                rb_vcam::CAMERA_NAME,
                if rb_vcam::is_registered() { "встановлена" } else { "не встановлена" }
            ),
        },
        Cmd::Devices => {
            let _ = wasapi_init();
            println!("Входи:");
            for d in devices::list_devices_with_format(Direction::Capture)? {
                println!("  {d}");
            }
            println!("Виходи:");
            for d in devices::list_devices_with_format(Direction::Render)? {
                println!("  {d}");
            }
        }
        Cmd::Audio {
            input,
            output,
            strength,
            natural,
            velvet,
            nasal,
            warmth,
            soft,
            no_comp,
            gain,
            bypass,
            latency,
        } => {
            let controls = Arc::new(AudioControls::default());
            controls.atten_lim_db.store(strength);
            controls.natural.store(natural);
            controls.velvet.store(velvet);
            controls.nasal.store(nasal);
            controls.warmth_db.store(warmth);
            controls.soft_db.store(soft);
            controls.compressor_enabled.store(!no_comp, Ordering::Relaxed);
            controls.output_gain_db.store(gain);
            controls.denoise_enabled.store(!bypass, Ordering::Relaxed);
            let cfg = AudioConfig { input, output, target_latency_ms: latency };
            let _p = AudioPipeline::start(cfg, controls.clone())?;
            println!("Працює. Ctrl+C — вихід.");
            loop {
                std::thread::sleep(Duration::from_millis(200));
                print!(
                    "\rвхід {:>6.1} dB | вихід {:>6.1} dB | SNR {:>5.1} dB | ніс -{:>3.1} dB | DFN {:>4.0} мкс | недобори {} | дрейф {}   ",
                    lin_to_db(controls.input_peak.load()),
                    lin_to_db(controls.output_peak.load()),
                    controls.lsnr_db.load(),
                    controls.nasal_cut_db.load(),
                    controls.dsp_time_us.load(),
                    controls.underruns.load(Ordering::Relaxed),
                    controls.drift_corrections.load(Ordering::Relaxed),
                );
                let _ = std::io::stdout().flush();
            }
        }
    }
    Ok(())
}

fn parse_mode(s: &str) -> Result<rb_video::BgMode> {
    use rb_video::BgMode::*;
    Ok(match s.to_lowercase().as_str() {
        "off" | "none" => Off,
        "blur" => Blur,
        "remove" => Remove,
        "replace" => Replace,
        other => anyhow::bail!("невідомий ефект «{other}» (off/blur/remove/replace)"),
    })
}

/// Шукає модель у models\ поруч з exe (і вище по дереву) та в поточній папці.
fn find_model(name: &str) -> Result<std::path::PathBuf> {
    let mut dirs = vec![std::env::current_dir()?];
    if let Ok(exe) = std::env::current_exe() {
        dirs.extend(exe.ancestors().skip(1).map(|p| p.to_path_buf()));
    }
    for d in dirs {
        let p = d.join("models").join(name);
        if p.exists() {
            return Ok(p);
        }
    }
    anyhow::bail!("модель {name} не знайдено в папці models")
}

/// Завантажує PNG/JPG як BGRA-кадр (для заміни фону).
pub fn load_image(path: &std::path::Path) -> Result<rb_core::Frame> {
    let img = image::open(path)
        .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?
        .to_rgba8();
    let (w, h) = img.dimensions();
    let mut data = img.into_raw();
    for px in data.chunks_exact_mut(4) {
        px.swap(0, 2); // RGBA -> BGRA
    }
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    Ok(rb_core::Frame {
        width: w,
        height: h,
        data,
        timestamp_hns: 0,
        captured_at: std::time::Instant::now(),
        seq: SEQ.fetch_add(1, Ordering::Relaxed),
    })
}

fn save_png(path: &std::path::Path, f: &rb_core::Frame) -> Result<()> {
    let mut rgba = f.data.clone();
    for px in rgba.chunks_exact_mut(4) {
        px.swap(0, 2); // BGRA -> RGBA
        px[3] = 255; // у кадрі камери альфа не визначена
    }
    let file = std::io::BufWriter::new(std::fs::File::create(path)?);
    let mut enc = png::Encoder::new(file, f.width, f.height);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header()?.write_image_data(&rgba)?;
    Ok(())
}

/// Windows 11 вмикає для фонових програм (вікно сховане в трей) «режим ефективності» EcoQoS:
/// знижує частоту ядер і загрублює таймери. Для живого звуку це недобори й клацання,
/// тож просимо систему не пригальмовувати нас (обробка й так легка).
fn opt_out_power_throttling() {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, ProcessPowerThrottling, SetProcessInformation, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        PROCESS_POWER_THROTTLING_STATE,
    };
    let st = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        StateMask: 0, // 0 = вимкнено
    };
    let r = unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            &st as *const _ as *const _,
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    };
    if let Err(e) = r {
        log::debug!("EcoQoS: {e}");
    }
}

fn wasapi_init() -> Result<()> {
    rb_audio::pipeline::com_init()
}
