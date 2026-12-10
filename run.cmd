@echo off
rem Build the calculator, serve it on this computer and open it in the browser.
rem   run.cmd           build, serve, open
rem   run.cmd --check   build and run the headless checks instead
setlocal
cd /d "%~dp0"

where cargo >nul 2>nul || (echo Rust is missing. Install it from https://rustup.rs & goto :failed)
where node >nul 2>nul || (echo Node.js is missing. Install it from https://nodejs.org & goto :failed)
if not exist "firmware\armfir-2025-15270.elf" (echo firmware\armfir-2025-15270.elf is missing. & goto :failed)

echo Building...
cargo build --offline --release -q --target wasm32-unknown-unknown -p prime-wasm
if errorlevel 1 (
  echo.
  echo The build failed. If it says the wasm32 target is missing, run:
  echo   rustup target add wasm32-unknown-unknown
  goto :failed
)
copy /y "target\wasm32-unknown-unknown\release\prime_wasm.wasm" "web\prime_wasm.wasm" >nul || goto :failed
cargo run --offline --release -q -p prime-cli -- --pack-disk workspace web\disk.bin || goto :failed

if /i "%~1"=="--check" (
  node web\verify.mjs || goto :failed
  node web\page-check.mjs || goto :failed
  node web\jit-check.mjs || goto :failed
  node web\calculator-check.mjs || goto :failed
  node web\usb-check.mjs || goto :failed
  exit /b 0
)
node tools\serve.mjs --open
exit /b %errorlevel%

:failed
echo.
if "%~1"=="" pause
exit /b 1
