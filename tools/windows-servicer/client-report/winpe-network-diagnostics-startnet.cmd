@echo off
wpeinit
"%SYSTEMROOT%\System32\diskless-windows-servicer.exe" winpe-network-diagnostics "%SYSTEMROOT%\System32\diskless-server.txt" "%SYSTEMROOT%\System32\network-diagnostics-id.txt"
wpeutil reboot
