@echo off
rem WinPE startup for the NIC inventory image (boot-inventory.wim).
rem Runs the inventory reporter, then reboots back to the normal boot menu
rem whether the upload succeeded or failed.
wpeinit
"%SYSTEMROOT%\System32\diskless-windows-servicer.exe" winpe-inventory "%SYSTEMROOT%\System32\diskless-server.txt"
wpeutil reboot
