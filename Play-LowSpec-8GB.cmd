@echo off
setlocal EnableExtensions DisableDelayedExpansion

set "EXE=%~dp0darner.exe"
if not exist "%EXE%" set "EXE=%~dp0target\release\darner.exe"
if not exist "%EXE%" (
  echo [LowSpec-8GB] darner.exe not found next to this script or in target\release\darner.exe.
  echo Download v0.8.0-lowspec from GitHub Releases or run cargo build --release --locked -p darner.
  pause
  exit /b 1
)

set "GAME=%~dp0game_scarlett_master.exe"
set "COMMON_ARGS=--series-s --fps 1000 --set DARNER_CARD_ALL=0 --set DARNER_CARD_WINDOWS_MB=1024 --set DARNER_CARD_WINDOWS_PERCENT=80 --set DARNER_WINDOW_GROW=1 --set DARNER_CARD_WINDOWS_IDLE_MS=60000 --set DARNER_TEXTURE_POOL=0 --set DARNER_TEXTURE_BUDGET_MB=2500 --set DARNER_TEXTURE_SOFT_MB=2300 --set DARNER_TEX_PARK_MAX_MB=2560 --set DARNER_SMALL_CARD_HEADROOM_MB=512 --set DARNER_SLOT_EVICT_PERCENT=92 --set DARNER_SLOT_EVICT_LOW_PERCENT=85 --set DARNER_PARK_COMPACT_WASTE=1 --set DARNER_ALLOCATOR_TRIM_S=15 --set DARNER_WIDE_THREADS=12 --set DARNER_LIST_VIEWS_FRAME=1 --set DARNER_DIRECT_DYNAMIC_CBV=1 --set DARNER_REFRESH_WITHIN=1 --set DARNER_ALIAS_DIRECT=1 --set DARNER_LEVELS_ON_DEMAND=1 --set DARNER_BVH_NO_HIT=1 --set DARNER_PLACED_SEEN=1 --set DARNER_VIEWS_SHARDED=1 --set DARNER_SHADOW_SHARDED=1 --set DARNER_SCREEN_WAIT_MS=0 --set DARNER_WC_BAR=0 --set DARNER_UPDATE_CHECK=0 --set DARNER_ADVISOR=1"

if exist "%GAME%" (
  "%EXE%" play "%GAME%" %COMMON_ARGS% %*
) else (
  "%EXE%" play %COMMON_ARGS% %*
)
exit /b %ERRORLEVEL%
