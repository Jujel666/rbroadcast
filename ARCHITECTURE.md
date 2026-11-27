# rbroadcast — аналог NVIDIA Broadcast на Rust

Ціль: щоденне використання під час стрімів та ігор. Якість максимальна, але
з жорстким бюджетом ресурсів, щоб не забирати FPS у гри.

Залізо (цільове): RTX 4070 Ti SUPER 16 GB, Logitech C920 (1080p30 MJPEG),
мікрофон fifine, Windows 11.

## Як влаштований NVIDIA Broadcast і що ми беремо

| NVIDIA Broadcast                        | rbroadcast                                                        |
|-----------------------------------------|-------------------------------------------------------------------|
| Maxine Video Effects SDK (TensorRT)     | ONNX Runtime (`ort`) з TensorRT EP → CUDA EP → DirectML fallback   |
| Background removal / blur / replace     | Robust Video Matting (RVM, рекурентна → стабільна в часі, волосся) |
| Auto frame (AR SDK, face tracking)      | Детектор облич YuNet/SCRFD + згладжений crop (One-Euro filter)     |
| Video noise removal                     | Пізніше: легкий темпоральний денойз у шейдері                      |
| Maxine Audio Effects SDK: noise removal | DeepFilterNet3 (нативний Rust, 48 кГц, 10 мс hop, CPU)             |
| Room echo removal                       | DeepFilterNet (частково) + пізніше окрема dereverb-модель          |
| Speaker denoise                         | Той самий аудіо-ланцюг на loopback виходу                          |
| Віртуальна камера «NVIDIA Broadcast»    | Windows 11 `MFCreateVirtualCamera` + власний Media Source (COM DLL) |
| Віртуальний мікрофон (kernel driver)    | VB-Audio Virtual Cable як транспорт (свій драйвер вимагає підпису) |

## Потоки даних

```
 C920 ──MF capture──► decode MJPEG ──► [GPU] RVM matting ──► composite (wgpu) ──► shared texture ──► vcam DLL ──► OBS/Discord
                                         ▲ low-priority CUDA stream, ≤30 fps, downsample 0.25–0.4

 Mic ──WASAPI──► ring buffer ──► HPF ─► DeepFilterNet3 ─► gate/AGC/limiter ──► WASAPI ──► "CABLE Input" ──► OBS/Discord
                 (MMCSS "Pro Audio", без алокацій у realtime-потоці)
```

## Крейти (Cargo workspace)

- `rb-core` — конфіг (TOML), типи кадрів/буферів, lock-free кільця, метрики.
- `rb-audio` — WASAPI вхід/вихід, DSP-ланцюг, DeepFilterNet.
- `rb-video` — захоплення камери (Media Foundation), декодування, ефекти.
- `rb-infer` — обгортка над ONNX Runtime, вибір execution provider, FP16.
- `rb-vcam` — `cdylib` Media Source для віртуальної камери Windows 11.
- `rb-app` — UI (egui), трей, оркестрація, пресети, «ігровий режим».

## Бюджет продуктивності (під час гри)

- Аудіо: затримка ≤ 30 мс, CPU ≤ 1 ядро × 10%.
- Відео: ≤ 5 мс GPU на кадр 1080p, ≤ 1 GB VRAM, пріоритет нижчий за гру.
- «Ігровий режим»: знижує роздільність інференсу та FPS ефекту, якщо GPU завантажений.

## Етапи

0. Тулчейн + каркас workspace.
1. **Аудіо**: мікрофон → DeepFilterNet → VB-Cable. Робочий CLI, можна користуватися одразу.
2. **Відео-захоплення**: C920 1080p30 + прев'ю у вікні egui.
3. **Інференс**: RVM на TensorRT/CUDA; blur / remove / replace фону.
4. **Віртуальна камера**: MF Media Source DLL, реєстрація, передача кадрів через shared D3D11 texture.
5. **UI та щоденне використання**: трей, автозапуск, пресети, ігровий режим, збереження налаштувань.
6. **Додатково**: auto frame, speaker denoise, dereverb, відео-денойз.

## Ліцензії моделей

- DeepFilterNet — MIT/Apache-2.0.
- RVM — GPL-3.0 (для особистого використання ок; при розповсюдженні — GPL).
- YuNet — Apache-2.0.
