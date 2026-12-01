@echo off
setlocal EnableDelayedExpansion

REM Usage: smoke-test.bat ["path\to\Lossless.dll"] ["path\to\input.mp4"]
set "DLL=%~1"
if "%DLL%"=="" if exist "%USERPROFILE%\Documents\lsfg-vk.dll" set "DLL=%USERPROFILE%\Documents\lsfg-vk.dll"
if "%DLL%"=="" if exist "%USERPROFILE%\Documents\Lossless.dll" set "DLL=%USERPROFILE%\Documents\Lossless.dll"
if "%DLL%"=="" set "DLL=C:\Program Files (x86)\Steam\steamapps\common\Lossless Scaling\Lossless.dll"
set "INPUT=%~2"
if "%INPUT%"=="" set "INPUT=input.mp4"

if not exist "bridge.exe" (echo bridge.exe missing & exit /b 1)
if not exist "%DLL%" (echo DLL not found: %DLL% & exit /b 1)
if not exist "%INPUT%" (echo video not found: %INPUT% & exit /b 1)
where ffmpeg >nul 2>&1 || (echo ffmpeg not in PATH & exit /b 1)

echo === bridge help ===
bridge.exe --help

echo === 1-second decode -^> bridge -^> encode ===
ffmpeg -v error -i "%INPUT%" -t 1 -vf scale=852:480 -f rawvideo -pix_fmt rgba - 2>decode.log ^
 | bridge.exe --dll "%DLL%" --width 852 --height 480 --flow 0.5 --multiplier 2 --performance --no-fp16 2>bridge.log ^
 | ffmpeg -v error -f rawvideo -pix_fmt rgba -s 852x480 -r 48 -i - -c:v libx264 -preset ultrafast -y smoke.mp4 2>encode.log

echo === logs ===
type bridge.log
echo smoke.mp4: %~dp0smoke.mp4
