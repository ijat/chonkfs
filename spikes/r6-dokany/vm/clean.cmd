@echo off
rem Empties a mount's root between two winfsp-tests runs (r6 copy of r5's): a test that aborts leaves its files behind
rem (a read-only file0 fails the next test on a name collision), and the tests assume an empty root.
rem usage: clean.cmd X:   -> prints what is left (nothing when clean)
del /f /q /a %1\* >nul 2>&1
for /d %%d in (%1\*) do rd /s /q "%%d" >nul 2>&1
dir /b /a %1\ 2>nul
exit /b 0
