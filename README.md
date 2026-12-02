# rbroadcast

Аналог NVIDIA Broadcast на Rust. Архітектура — [ARCHITECTURE.md](ARCHITECTURE.md).

## Щоденне використання

Запусти rbroadcast з ярлика (або `target\release\rbroadcast.exe`). Працює лише одна копія: повторний
запуск показує вже відкрите вікно. Журнал: `%APPDATA%\rbroadcast\rbroadcast.log`. Відкриється вікно з вкладками:

- **Мікрофон** — шумодав DeepFilterNet3 і студійний ланцюг: розбірливість (5 кГц), «повітря» (12 кГц),
  теплота, бархатність, де-есер, вирівнювач гучності, компресор, лімітер з передбаченням; стилі «Студія»,
  «Тепло й м'яко», «Природно»; метри рівня.
  У Discord/OBS обери мікрофон «CABLE Output (VB-Audio Virtual Cable)».
- **Камера** — фон (розмиття / видалення / заміна), прев'ю, віртуальна камера «rbroadcast Camera».
- **Загальне** — автозапуск з Windows, закриття в трей, ігровий режим, встановлення віртуальної камери.

Налаштування зберігаються автоматично в `%APPDATA%\rbroadcast\config.toml`.
Закриття вікна ховає програму в трей (подвійний клік по значку — показати; меню — вимкнути шумодав/камеру, вийти).

Ігровий режим «Авто»: коли гра навантажує GPU ≥ 88% понад 3 с — нейромережа переходить на половинну
роздільність; повертається після 10 с < 65%. Коли вікно сховане і камеру ніхто не дивиться — обробка відео
стає на паузу, а камера читається лише ~5 кадрів/с без декодування в програму (так само, коли вікно
згорнуте на панель задач).

Синхронізація звуку з відео («Загальне»): поки віртуальну камеру хтось дивиться, програма міряє
затримку відео (від зйомки камерою до віртуальної камери) і звуку (від мікрофона до CABLE) одним
годинником QPC і плавно затримує звук на різницю. Корекція нечутна: у паузах швидка, під час мови
дуже повільна. Повзунок «поправка» — для решти розбіжності на боці програми трансляції.

## Інсталятор

```powershell
# потрібен Inno Setup 6: winget install JRSoftware.InnoSetup
powershell -ExecutionPolicy Bypass -File installer\build.ps1
```

Результат: `dist\rbroadcast-setup-<версія>.exe` — ставить у Program Files, реєструє віртуальну камеру,
ярлики, автозапуск, видалення через «Програми». VB-Cable ставиться окремо.

## Моделі

Моделі не зберігаються в git. Завантаж у папку `models\`:

```powershell
New-Item -ItemType Directory -Force models
Invoke-WebRequest https://github.com/PeterL1n/RobustVideoMatting/releases/download/v1.0.0/rvm_mobilenetv3_fp16.onnx -OutFile models\rvm_mobilenetv3_fp16.onnx
```

DeepFilterNet3 вбудовується в бінарник під час збірки.

## Збірка

```powershell
cargo build --release
```

Бінарник: `target\release\rbroadcast.exe`. Збирається під AVX2 (`.cargo/config.toml`, x86-64-v3:
Intel Haswell 2013+ / AMD Ryzen); для старіших процесорів прибери цей файл.

Важкі відеопотоки (камера, ефекти, віртуальна камера, спільний пул rayon на 4 потоки) працюють зі
зниженим пріоритетом — коли гра впирається в процесор, Windows віддає ядра спершу їй.

## Етап 1: шумодав мікрофона

```powershell
# список пристроїв
.\target\release\rbroadcast.exe devices

# мікрофон fifine -> DeepFilterNet3 -> VB-Cable
.\target\release\rbroadcast.exe audio -i fifine
```

Далі в OBS / Discord / грі вибери мікрофон **CABLE Output (VB-Audio Virtual Cable)**.

Почути себе: Панель керування → Звук → Запис → CABLE Output → Властивості →
Прослуховування → «Прослуховувати цей пристрій».

Параметри:

| Параметр          | Опис                                                        |
|-------------------|-------------------------------------------------------------|
| `-s, --strength`  | Сила придушення в dB (за замовч. 53; 100 = максимум)         |
| `-n, --natural`   | Природність 0..1: домішок оригінального голосу під час мови (0.33) |
| `-v, --velvet`    | Бархатність 0..1: тіло 220 Гц, м'який верх, лампова сатурація (0.5) |
| `--nasal`         | Придушення носового гудіння/гугнявості 0..1 (0.6, 0 = вимк.) |
| `--warmth`        | Теплота, dB — підйом низу ~150 Гц (1.5)                      |
| `--soft`          | М'якість, dB — зрізання верху від 6 кГц (2.5)                |
| `--no-comp`       | Вимкнути компресор                                           |
| `-g, --gain`      | Підсилення на виході, dB                                     |
| `--bypass`        | Без шумодава (для порівняння A/B)                            |
| `--latency`       | Буфер між мікрофоном і виходом, мс (за замовчуванням 20)     |

## Етап 2: камера

```powershell
# вікно перегляду (C920, 1920x1080 @ 30 fps MJPEG)
.\target\release\rbroadcast.exe camera

# камери та всі їх режими
.\target\release\rbroadcast.exe camera --list

# зберегти кадр / заміряти fps без вікна
.\target\release\rbroadcast.exe camera --snapshot frame.png
.\target\release\rbroadcast.exe camera --bench 5
```

Інша роздільність: `--width 1280 --height 720 --fps 30`.

## Етап 3: ефекти фону (RVM на GPU)

```powershell
# вікно з керуванням: розмиття / видалення / заміна
.\target\release\rbroadcast.exe camera

# одразу з потрібним ефектом
.\target\release\rbroadcast.exe camera -e remove
.\target\release\rbroadcast.exe camera -e replace --bg-image D:\bg.jpg
.\target\release\rbroadcast.exe camera -e blur --blur 0.8

# заміри швидкості
.\target\release\rbroadcast.exe camera --bench 10
```

- Модель: `models\rvm_mobilenetv3_fp16.onnx` (FP16 → тензорні ядра через DirectML).
  Для порівняння є FP32: `--model models\rvm_mobilenetv3_fp32.onnx`.
- `RB_INFER_SCALE=2` — рахувати мережу на половинній роздільності (швидше, трохи менше деталей).
- `--cpu` — резервний режим без GPU.

## Етап 4: віртуальна камера

```powershell
# один раз (права адміністратора): копіює DLL у C:\Program Files\rbroadcast і реєструє її
.\target\release\rbroadcast.exe vcam install

# статус / видалення
.\target\release\rbroadcast.exe vcam status
.\target\release\rbroadcast.exe vcam uninstall
```

Поки працює `rbroadcast` (вікно камери), у системі є камера **rbroadcast Camera** —
вибери її в OBS / Discord / браузері. Формат: NV12 1920x1080 @ 30 fps.
Якщо програму закрито під час використання камери — показується заставка (сірий кадр зі смугою).
Журнал DLL: `%ProgramData%\rbroadcast\vcam.log`.
Після перезбирання `rb_vcam.dll` знову виконай `vcam install`, щоб оновити копію в Program Files.

Заміри (RTX 4070 Ti SUPER, 1080p): ефект 29.7 fps (= fps камери), нейромережа ~11 мс,
затримка камера→результат ~20 мс. На одному ядрі: композит розмиття ~9 мс, видалення/заміна ~1.2–2.5 мс, підготовка входу мережі
~1.3 мс, конвертація в NV12 ~1.9 мс
(`cargo test -p rb-video --release bench_ -- --ignored --nocapture --test-threads=1`).
Апаратне декодування MJPEG через MF (`RB_CAM_HW=1`) на цій системі зависає, тому вимкнене.

## Ліцензія

Код rbroadcast — на вибір **MIT** ([LICENSE-MIT](LICENSE-MIT)) або **Apache-2.0** ([LICENSE-APACHE](LICENSE-APACHE)).

Вкладені сторонні компоненти мають власні ліцензії, повний перелік і тексти — у [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt).
Зверни увагу: модель **RVM** (`rvm_mobilenetv3_*.onnx`) поширюється під **GPL-3.0**
([PeterL1n/RobustVideoMatting](https://github.com/PeterL1n/RobustVideoMatting)). Інсталятор вкладає її без змін
окремим файлом. Якщо поширюєш rbroadcast разом із моделлю, дотримуйся умов GPL-3.0 щодо неї.

Конфіденційність — [PRIVACY.md](PRIVACY.md), повідомлення про вразливості — [SECURITY.md](SECURITY.md), зміни — [CHANGELOG.md](CHANGELOG.md).

## Торговельні марки та застереження

NVIDIA і NVIDIA Broadcast — торговельні марки NVIDIA Corporation; Windows і DirectML — Microsoft Corporation;
Discord, OBS Studio, VB-Audio — їхніх власників. rbroadcast — незалежний проект, не пов'язаний із цими компаніями
і не схвалений ними. Назви вжито лише для опису сумісності та призначення.

Програма надається «як є», без жодних гарантій (див. розділ 7 Apache-2.0 / текст MIT).
