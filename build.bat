@echo off
rem Builds a new ceebuild-sync.exe and copies it into server_package\.
rem Needs Rust (x86_64-pc-windows-gnu) and dlltool.exe + as.exe in %LOCALAPPDATA%\ceebuild-build-bin.
setlocal
for %%I in ("%LOCALAPPDATA%") do set "LA=%%~sI"
set "PATH=%LA%\ceebuild-build-bin;%USERPROFILE%\.cargo\bin;%PATH%"
set "CARGO_TARGET_DIR=%LA%\ceebuild-sync-target"

pushd "%~dp0rust_sync" || exit /b 1
cargo build --release
if errorlevel 1 (popd & echo BUILD FAILED & exit /b 1)
cargo test --release
if errorlevel 1 (popd & echo TESTS FAILED & exit /b 1)
popd

copy /y "%CARGO_TARGET_DIR%\release\ceebuild-sync.exe" "%~dp0server_package\ceebuild-sync.exe" || exit /b 1
"%~dp0server_package\ceebuild-sync.exe" --help >nul 2>&1
echo.
echo New exe ready: %~dp0server_package\ceebuild-sync.exe
endlocal
