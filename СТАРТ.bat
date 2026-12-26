@echo off
chcp 65001 >nul
setlocal
cd /d "%~dp0"
title gigagate — панель управления

set "EXE=%~dp0gigagate.exe"
if not exist "%EXE%" set "EXE=%~dp0dist\gigagate.exe"
if not exist "%EXE%" set "EXE=%~dp0target\release\gigagate.exe"
if not exist "%EXE%" set "EXE=%~dp0target\debug\gigagate.exe"

if exist "%EXE%" (
    "%EXE%" %*
    if errorlevel 1 pause
    exit /b 0
)

echo Программа не найдена: %EXE%
echo.
echo Соберите её командой:
echo     cargo build --release
echo.
pause
