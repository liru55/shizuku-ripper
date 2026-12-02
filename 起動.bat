@echo off
cd /d "%~dp0"
cargo build --release
if errorlevel 1 (
  echo ビルドできなかった。
  pause
  exit /b 1
)
start "" "%~dp0target\release\dvdrip.exe"
