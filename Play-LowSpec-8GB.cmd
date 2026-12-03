@echo off
setlocal EnableExtensions DisableDelayedExpansion

set "EXE=%~dp0darner.exe"
if not exist "%EXE%" set "EXE=%~dp0target\release\darner.exe"
if not exist "%EXE%" (
  echo [LowSpec-8GB] darner.exe not found next to this script or in target\release\darner.exe.
  echo Download v0.7.0-lowspec from GitHub Releases or run cargo build --release --locked -p darner.
  pause
  exit /b 1
)

set "GAME=%~dp0game_scarlett_master.exe"
set "COMMON_ARGS=--series-s --fps 1000 --set DARNER_SMALL_CARD_HEADROOM_MB=512 --set DARNER_TEX_PARK_MAX_MB=3072 --set DARNER_SHARED_PRESSURE=1 --set DARNER_PARK_COMPACT_WASTE=1 --set DARNER_ALLOCATOR_TRIM_S=15 --set DARNER_WIDE_THREADS=12 --set DARNER_LIST_VIEWS_FRAME=1 --set DARNER_DIRECT_DYNAMIC_CBV=1 --set DARNER_REFRESH_WITHIN=1 --set DARNER_LDS_ISOLATED_ADD=1 --set DARNER_WC_BAR=0 --set DARNER_UPDATE_CHECK=0 --set DARNER_ADVISOR=0"

if exist "%GAME%" (
  "%EXE%" play "%GAME%" %COMMON_ARGS% %*
) else (
  "%EXE%" play %COMMON_ARGS% %*
)
exit /b %ERRORLEVEL%
