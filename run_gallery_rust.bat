@echo off
setlocal
cd /d "%~dp0"
if not exist ".env" (
  echo .env not found. Create .env next to this batch file first.
  pause
  exit /b 1
)
where cargo >nul 2>nul
if errorlevel 1 (
  echo Rust ^(cargo^) not found. Install from https://rustup.rs/
  pause
  exit /b 1
)
echo First run builds the program and may take a few minutes.
cargo run --release --locked
if errorlevel 1 (
  echo Failed. See messages above.
  pause
  exit /b 1
)
start "" "gallery\index.html"
endlocal
