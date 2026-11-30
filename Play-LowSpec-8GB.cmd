@echo off
:: SPDX-License-Identifier: GPL-3.0-or-later
:: One-click launcher tuned for 8 GB VRAM RTX GPUs + 16 GB RAM hosts.
setlocal
set "EXE=%~dp0victory.exe"
if not exist "%EXE%" set "EXE=%~dp0target\release\victory.exe"
if not exist "%EXE%" (
  echo victory.exe not found beside this script or in target\release\.
  pause
  exit /b 1
)
set "GAME=%~dp0game_scarlett_master.exe"
if exist "%GAME%" (
  "%EXE%" play "%GAME%" --series-s --dlss quality --fps 1000 --set VICTORY_CARD_ALL=0 --set VICTORY_COMPILE_MEMORY=1 --set VICTORY_TEXTURE_SOFT_MB=2048 --set VICTORY_TEXTURE_ROOM_PERCENT=80 --set VICTORY_SAMPLED_EVICT=0 --set VICTORY_MAP_ONCE=1 --set VICTORY_POOL_SMALL=1 --set VICTORY_SPARE_SCALE=1 --set VICTORY_RIPE_BLOCKS=2 --set VICTORY_CARD_CPU_HEAP=1 --set VICTORY_LIST_LAZY=1 --set VICTORY_ALLOCATOR_TRIM_S=10 %*
) else (
  "%EXE%" play --series-s --dlss quality --fps 1000 --set VICTORY_CARD_ALL=0 --set VICTORY_COMPILE_MEMORY=1 --set VICTORY_TEXTURE_SOFT_MB=2048 --set VICTORY_TEXTURE_ROOM_PERCENT=80 --set VICTORY_SAMPLED_EVICT=0 --set VICTORY_MAP_ONCE=1 --set VICTORY_POOL_SMALL=1 --set VICTORY_SPARE_SCALE=1 --set VICTORY_RIPE_BLOCKS=2 --set VICTORY_CARD_CPU_HEAP=1 --set VICTORY_LIST_LAZY=1 --set VICTORY_ALLOCATOR_TRIM_S=10 %*
)
echo.
pause
