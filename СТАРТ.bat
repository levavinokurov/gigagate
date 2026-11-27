@echo off
chcp 65001 >nul
setlocal
cd /d "%~dp0"
title gigachat-openai — панель управления

set "EXE=%~dp0gigachat-openai.exe"
if not exist "%EXE%" set "EXE=target\release\gigachat-openai.exe"
if not exist "%EXE%" set "EXE=target\debug\gigachat-openai.exe"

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