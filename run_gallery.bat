@echo off
cd /d %~dp0
python export_gallery.py
if errorlevel 1 (
  echo.
  echo Error occurred. Check the messages above.
  pause
  exit /b 1
)
echo.
echo Done. Opening gallery...
start "" "gallery\index.html"
pause
