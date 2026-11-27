@echo off
chcp 65001 >nul
setlocal
cd /d "%~dp0"
title gigachat-openai — панель управления

set "MGR=%~dp0gigachat-manager.exe"
if not exist "%MGR%" set "MGR=target\release\gigachat-manager.exe"
if not exist "%MGR%" set "MGR=target\debug\gigachat-manager.exe"

if exist "%MGR%" (
    "%MGR%" %*
    if errorlevel 1 pause
    exit /b 0
)

echo Панель не найдена: %MGR%
echo.
echo Соберите её командой:
echo     cargo build --release --bin gigachat-manager --features manager
echo.
pause