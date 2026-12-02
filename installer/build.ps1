# Збирає release і інсталятор: dist\rbroadcast-setup-<версія>.exe
# Потрібно: Rust, Inno Setup 6 (winget install JRSoftware.InnoSetup), модель у models\.
$ErrorActionPreference = "Stop"
$root = Split-Path $PSScriptRoot -Parent
Set-Location $root
$env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"

$version = (Select-String -Path Cargo.toml -Pattern '^version\s*=\s*"(.+)"').Matches[0].Groups[1].Value
Write-Host "rbroadcast $version"

cargo build --release -p rb-app -p rb-vcam
if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

$stage = Join-Path $PSScriptRoot "stage"
Remove-Item $stage -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$stage\models" | Out-Null

$rel = Join-Path $root "target\release"
Copy-Item "$rel\rbroadcast.exe", "$rel\rb_vcam.dll" $stage
# DirectML.dll у target — символьне посилання на кеш ort; копіюємо справжній файл.
$dml = Get-Item "$rel\DirectML.dll"
$dmlSrc = if ($dml.LinkType) { $dml.Target | Select-Object -First 1 } else { $dml.FullName }
Copy-Item $dmlSrc "$stage\DirectML.dll"
$model = Join-Path $root "models\rvm_mobilenetv3_fp16.onnx"
if (-not (Test-Path $model)) { throw "немає $model (див. README)" }
Copy-Item $model "$stage\models\"
Copy-Item README.md, LICENSE-MIT, LICENSE-APACHE, THIRD-PARTY-NOTICES.txt, PRIVACY.md, CHANGELOG.md $stage

$iscc = @("${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe", "$env:ProgramFiles\Inno Setup 6\ISCC.exe",
          "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe") | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $iscc) { throw "Inno Setup 6 не знайдено (winget install JRSoftware.InnoSetup)" }
& $iscc "/DAppVersion=$version" (Join-Path $PSScriptRoot "rbroadcast.iss")
if ($LASTEXITCODE -ne 0) { throw "ISCC failed" }
Get-Item (Join-Path $root "dist\rbroadcast-setup-$version.exe")
