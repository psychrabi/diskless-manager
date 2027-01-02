# Runs only in the dedicated WinPE installer image. Never execute on the server.
param([switch]$OperatorGui, [switch]$OfferGui)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$Base = '@@URL@@'
$ExpectedIqn = '@@IQN@@'
$ExpectedBootMac = '@@BOOT_NIC_MAC@@'
$ExpectedBytes = [UInt64]'@@BYTES@@'
$AdaptExisting = @@ADAPT_EXISTING@@
$CaptureWindows = @@CAPTURE_WINDOWS@@
$RawCapture = @@RAW_CAPTURE@@
$ImageIndex = @@IMAGE_INDEX@@
$Portal = '@@PORTAL@@'
$InitiatorIqn = '@@INITIATOR@@'
$ChapUser = '@@CHAP_USER@@'
$ChapSecret = '@@CHAP_SECRET@@'
$Disk = $null
$ImagePath = $null
$TemporaryMounts = @()
function ConvertTo-NormalizedMac([string]$Value) {
    if ([string]::IsNullOrWhiteSpace($Value)) { return $null }
    $Hex = ($Value -replace '[^0-9A-Fa-f]', '').ToLowerInvariant()
    if ($Hex.Length -ne 12) { return $null }
    return ($Hex -replace '(..)(?=.)', '$1:')
}
function Find-PhysicalAdapterByMac([string]$Mac) {
    $TargetMac = ConvertTo-NormalizedMac $Mac
    if (-not $TargetMac) { return @() }
    return @(Get-CimInstance Win32_NetworkAdapter | Where-Object {
        $_.PhysicalAdapter -and $_.PNPDeviceID -and
        (ConvertTo-NormalizedMac $_.MACAddress) -eq $TargetMac
    })
}
function Get-FirmwareIbftMac([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { return $null }
    $ExitCode = 1
    $Text = ''
    try {
        $Output = @(& $Path winpe-boot-nic 2>$null)
        $ExitCode = $LASTEXITCODE
        $Text = (($Output | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }) -join "`n").Trim()
    } catch {
        $Text = $_.Exception.Message
    }
    $Response = $null
    if ($Text) {
        try { $Response = $Text | ConvertFrom-Json -ErrorAction Stop } catch { $Response = $null }
    }
    if ($ExitCode -ne 0 -or -not $Response -or $Response.ok -ne $true) {
        $Reason = if ($Response -and $Response.error) { [string]$Response.error } elseif ($Text) { $Text } else { "exit code $ExitCode" }
        Write-Warning "Firmware iBFT boot NIC lookup failed: $Reason; falling back to the bound MAC or iSCSI session"
        return $null
    }
    return (ConvertTo-NormalizedMac ([string]$Response.boot_mac))
}
function Report([string]$State, [int]$Progress, [string]$Message) {
    Invoke-RestMethod -Uri "$Base/report" -Method Post -ContentType 'application/json' -Body (@{state=$State;progress=$Progress;message=$Message} | ConvertTo-Json -Compress) | Out-Null
    if ($OperatorGui) { Write-Output "DISKLESS_GUI_STATUS $Message" }
}
# Map one long step onto the session progress between $From and $To. Each whole
# percent is sent once. A lost report never stops the installation.
$LastProgress = 0
function Update-InstallProgress([int]$From, [int]$To, [double]$Fraction, [string]$Message) {
    # Doubles only: PowerShell 5.1 picks [Math] overloads from the first argument,
    # so an integer there fails on sizes above 2 GiB.
    $Percent = $From + [int][Math]::Floor([double]($To - $From) * [Math]::Min([double]1, $Fraction))
    if ($Percent -le $script:LastProgress) { return }
    $script:LastProgress = $Percent
    try { Report 'installing' $Percent $Message } catch { Write-Warning "Could not report progress: $($_.Exception.Message)" }
}
function Receive-WindowsImage([string]$Uri, [string]$Destination, [UInt64]$ExpectedLength) {
    # Stream straight to disk; Invoke-WebRequest buffers the whole image in memory.
    $Client = New-Object System.Net.WebClient
    $Source = $null
    $Target = $null
    try {
        $Source = $Client.OpenRead($Uri)
        $Target = [IO.File]::Create($Destination)
        $Buffer = New-Object byte[] 1048576
        [UInt64]$Copied = 0
        while (($Count = $Source.Read($Buffer, 0, $Buffer.Length)) -gt 0) {
            $Target.Write($Buffer, 0, $Count)
            $Copied += $Count
            Update-InstallProgress 35 55 ([double]$Copied / [double]$ExpectedLength) 'Downloading the Windows image'
        }
    } finally {
        if ($Target) { $Target.Dispose() }
        if ($Source) { $Source.Dispose() }
        $Client.Dispose()
    }
}
function Invoke-DismWithProgress([string[]]$Arguments, [int]$From, [int]$To, [string]$Message) {
    # DISM redraws one line such as "[=====  58.0%  ]"; each redraw arrives as a line here.
    & 'dism.exe' @Arguments | ForEach-Object {
        if ($_ -match '^\s*\[[=\s]*(\d{1,3})[.,]?\d*%') {
            $Fraction = [int]$Matches[1] / 100
            Write-Host -NoNewline "`r$_"
            Update-InstallProgress $From $To $Fraction $Message
        } elseif ($_) { Write-Host $_ }
    }
    if ($LASTEXITCODE -ne 0) { throw "dism.exe failed with exit code $LASTEXITCODE" }
}
function Receive-WinPeFile([string]$Uri, [string]$Destination, [string]$Description) {
    for ($Attempt = 1; $Attempt -le 3; $Attempt++) {
        try {
            Invoke-WebRequest -UseBasicParsing -Uri $Uri -OutFile $Destination -TimeoutSec 120 -ErrorAction Stop
            return
        } catch {
            if (Test-Path -LiteralPath $Destination) { Remove-Item -LiteralPath $Destination -Force }
            $Failure = $_.Exception
            $StatusCode = if ($Failure.Response) { [int]$Failure.Response.StatusCode } else { 0 }
            $Transient = if ($StatusCode) {
                $StatusCode -in @(408, 429, 500, 502, 503, 504)
            } else {
                $Failure -is [Net.WebException] -and $Failure.Status -in @(
                    'Timeout', 'ConnectFailure', 'ConnectionClosed', 'KeepAliveFailure',
                    'NameResolutionFailure', 'ReceiveFailure', 'SendFailure'
                )
            }
            if (-not $Transient -or $Attempt -eq 3) { throw }
            Write-Warning "Could not download $Description (attempt $Attempt of 3); retrying"
            Start-Sleep -Seconds (2 * $Attempt)
        }
    }
}
function Run([string]$File, [string[]]$Arguments, [string]$Operation = $File) {
    & $File @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Operation failed with exit code $LASTEXITCODE" }
}
function Restart-WinPe([bool]$Reboot) {
    # Stripped WinPE images can ship a wpeutil.exe that never initializes
    # (0xC0000142 on invocation) and may lack shutdown.exe. CIM Reboot/Shutdown
    # works in both stripped and stock WinPE, so a failed wpeutil falls back to
    # it instead of failing an otherwise completed installation.
    $Action = if ($Reboot) { 'reboot' } else { 'shutdown' }
    try {
        & 'wpeutil.exe' $Action
        if ($LASTEXITCODE -eq 0) { return }
        Write-Warning "wpeutil $Action exited with code $LASTEXITCODE; falling back to CIM"
    } catch {
        Write-Warning "wpeutil $Action could not run ($($_.Exception.Message)); falling back to CIM"
    }
    $Method = if ($Reboot) { 'Reboot' } else { 'Shutdown' }
    $Os = Get-CimInstance Win32_OperatingSystem
    $Result = Invoke-CimMethod -InputObject $Os -MethodName $Method
    if ($Result -and $null -ne $Result.ReturnValue -and [int]$Result.ReturnValue -ne 0) {
        throw "CIM $Method failed with return code $($Result.ReturnValue)"
    }
}
function Invoke-Iscsi([string[]]$Arguments, [string]$Operation) {
    $Output = @(& 'iscsicli.exe' @Arguments 2>&1)
    if ($LASTEXITCODE -ne 0) {
        # Never echo the arguments: QLoginTarget carries the CHAP secret.
        # The version banner is the first line; the failure text comes last.
        $Detail = @($Output | Where-Object { -not [string]::IsNullOrWhiteSpace($_) } | Select-Object -Last 1)
        if (-not $Detail) { $Detail = "exit code $LASTEXITCODE" }
        throw "$Operation failed: $Detail"
    }
}
function Enable-IscsiInitiator {
    # WinPE keeps the initiator demand-start. The plain start is tried first
    # because a properly built image needs nothing else; an image that keeps the
    # WinPE marker together with a stale event-log service is retried once after
    # the workaround its own startnet.cmd ships (see below).
    $Filter = "Name='MSiSCSI'"
    $Service = Get-CimInstance Win32_Service -Filter $Filter -ErrorAction SilentlyContinue
    if (-not $Service) { throw 'This WinPE image lacks the Microsoft iSCSI Initiator service' }
    if ($Service.State -eq 'Running') { return }
    # msiscsi.sys is a demand-start kernel driver, and loading it creates the
    # port device the initiator service opens. WinPE never loads it by itself,
    # so the service alone stops after a couple of seconds with an open error.
    # Win32_Service does not list kernel drivers, so a Win32_Service probe calls
    # the port driver missing and leaves it unloaded.
    $PortFilter = "Name='iScsiPrt'"
    $Port = Get-CimInstance Win32_SystemDriver -Filter $PortFilter -ErrorAction SilentlyContinue
    $PortNote = 'missing'
    if ($Port -and $Port.State -ne 'Running') {
        $PortStart = Invoke-CimMethod -InputObject $Port -MethodName StartService
        Start-Sleep -Seconds 2
        $Port = Get-CimInstance Win32_SystemDriver -Filter $PortFilter -ErrorAction SilentlyContinue
        $PortNote = "$($Port.State)/$([int]$PortStart.ReturnValue)"
    } elseif ($Port) {
        $PortNote = 'running'
    }
    $RootDevice = "DeviceID LIKE 'ROOT\\\\ISCSIPRT%'"
    $DeviceBefore = @(Get-CimInstance Win32_PnPEntity -Filter $RootDevice -ErrorAction SilentlyContinue).Count
    $DeviceAfter = $DeviceBefore
    # The initiator service reads its discovery state from the software hive,
    # and a WinPE image carries no iSCSI key at all. Create the empty keys the
    # service opens at startup so it does not fail on a missing key. New-Item
    # -Force would delete an existing key with all of its values, so an image
    # that already persists discovery targets or RADIUS state keeps them.
    $Iscsi = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\iSCSI'
    foreach ($Key in @($Iscsi, "$Iscsi\Discovery", "$Iscsi\Discovery\Send Targets",
        "$Iscsi\Discovery\Static Targets", "$Iscsi\Discovery\Authentication Cache",
        "$Iscsi\Discovery\Tunnel Address", "$Iscsi\Radius")) {
        if (-not (Test-Path $Key)) {
            New-Item -Path $Key -Force | Out-Null
        }
    }
    $Now = $null
    for ($Attempt = 1; $Attempt -le 2 -and $Now.State -ne 'Running'; $Attempt++) {
        if ($Attempt -eq 2) {
            # The initiator service opens the Windows event log while it starts.
            # An image that still carries the WinPE marker and has the event log
            # service already running answers that open with access denied, so
            # the service exits 5 before it touches iSCSI at all. Remove the
            # marker and restart the event log, exactly as vendor startnet.cmd
            # files for such images do, then try the start once more.
            Remove-Item 'HKLM:\SYSTEM\CurrentControlSet\Control\MiniNT' -Recurse -Force -ErrorAction SilentlyContinue
            & net.exe stop eventlog 2>&1 | Out-Null
            & net.exe start eventlog 2>&1 | Out-Null
        }
        $Result = Invoke-CimMethod -InputObject $Service -MethodName StartService
        $Started = Get-Date
        do {
            Start-Sleep -Seconds 2
            $Now = Get-CimInstance Win32_Service -Filter $Filter
        } while ($Now.State -eq 'Start Pending' -and ((Get-Date) - $Started).TotalSeconds -lt 60)
    }
    if ($Now.State -ne 'Running') {
        $DeviceAfter = @(Get-CimInstance Win32_PnPEntity -Filter $RootDevice -ErrorAction SilentlyContinue).Count
        $Scm = @(Get-WinEvent -LogName 'System' -MaxEvents 60 -ErrorAction SilentlyContinue |
            Where-Object { $_.ProviderName -eq 'Service Control Manager' -and @(7000, 7023, 7009, 7043) -contains $_.Id } |
            Select-Object -First 1 | ForEach-Object { $_.Message -replace '\s+', ' ' })
        $EnumRoot = @(Get-ChildItem 'HKLM:\SYSTEM\CurrentControlSet\Enum\Root' -ErrorAction SilentlyContinue |
            ForEach-Object { $_.PSChildName }) -join ','
        $RootDevices = @(Get-CimInstance Win32_PnPEntity -ErrorAction SilentlyContinue |
            Where-Object { $_.DeviceID -like 'ROOT\*' } |
            ForEach-Object { "$($_.DeviceID)[$($_.ConfigManagerErrorCode)]" }) -join ' '
        $IscsiKeys = @(Get-ChildItem $Iscsi -Recurse -ErrorAction SilentlyContinue |
            ForEach-Object { $_.PSChildName }) -join ','
        $DevicePath = Test-Path -LiteralPath '\\.\ISCSIPRT'
        throw "The WinPE iSCSI initiator service ended $($Now.State) with exit $($Now.ExitCode): $($Scm -join ' '); ROOT\ISCSIPRT devices $DeviceBefore-$DeviceAfter; iScsiPrt $PortNote; EnumRoot $EnumRoot; present $RootDevices; iscsi keys $IscsiKeys; device path $DevicePath"
    }
}
function Get-TargetSessions([string]$Target) {
    # The iSCSI service is demand-start in WinPE, so the first probe can fail
    # instead of returning nothing; a stopped service is not a logged-in target.
    try {
        return @(Get-IscsiSession -ErrorAction Stop | Where-Object TargetNodeAddress -EQ $Target)
    } catch {
        return @()
    }
}
function Connect-Target([string]$Target, [string]$Portal) {
    $Sessions = @(Get-TargetSessions $Target)
    if ($Sessions.Count -gt 1) { throw 'Expected exactly one assigned iSCSI target session' }
    if ($Sessions.Count -eq 1) { return }
    # WinPE boots without the firmware iSCSI disk so wpeinit and this script do
    # not wait minutes on a SAN boot that the installer does not need yet. The
    # installer logs in to the same target itself once WinPE is up.
    if (-not (Get-Command 'iscsicli.exe' -ErrorAction SilentlyContinue)) {
        throw 'Dedicated WinPE requires the iSCSI Initiator (WinPE-iSCSI optional component) to connect the installer target: iscsicli.exe unavailable'
    }
    if (-not (Get-Service -Name 'MSiSCSI' -ErrorAction SilentlyContinue)) {
        throw 'Dedicated WinPE lacks the iSCSI Initiator service (WinPE-iSCSI optional component)'
    }
    if ((Get-Service -Name 'MSiSCSI').Status -ne 'Running') {
        Enable-IscsiInitiator
    }
    # The target admits only the client's assigned name. The running service owns
    # its node name and ignores an InitiatorName value under its registry
    # parameters, so set the name through the service before any login.
    Invoke-Iscsi @('NodeName', $InitiatorIqn) 'Set the installer iSCSI initiator name'
    # Discovery only seeds the portal list, and the session target is known by
    # name; a discovery session the target refuses must not stop the explicit
    # login below.
    & 'iscsicli.exe' @('QAddTargetPortal', $Portal) 2>$null | Out-Null
    Invoke-Iscsi @('QAddTarget', $Target, $Portal) 'Add the installer iSCSI target'
    if ($ChapUser) {
        Invoke-Iscsi @('QLoginTarget', $Target, $ChapUser, $ChapSecret) 'Log in to the installer iSCSI target'
    } else {
        Invoke-Iscsi @('QLoginTarget', $Target) 'Log in to the installer iSCSI target'
    }
    for ($Attempt = 0; $Attempt -lt 12; $Attempt++) {
        $Sessions = @(Get-TargetSessions $Target)
        if ($Sessions.Count -eq 1) { return }
        Start-Sleep -Seconds 5
    }
    throw 'The installer iSCSI login did not produce exactly one target session'
}
# Offline INFs that install the same driver version and service for the adapter's
# exact matching ID. The caller accepts only a single result.
function Find-EquivalentNicInf([string]$InfFolder, $Driver, [string]$Service, [switch]$AnyVersion) {
    if (-not $Driver.MatchingDeviceId -or -not $Driver.DriverVersion) { return }
    $Model = '(?im)^[^;=\r\n]+=\s*([^\s,;]+)\s*,[^;\r\n]*?' + [regex]::Escape($Driver.MatchingDeviceId) + '\s*(?:[,;]|\r?$)'
    $Version = '(?im)^\s*DriverVer\s*=[^,;\r\n]*,\s*' + [regex]::Escape($Driver.DriverVersion) + '\s*(?:;|\r?$)'
    $AddService = '(?im)^\s*AddService\s*=\s*' + [regex]::Escape($Service) + '\s*,'
    foreach ($File in @(Get-ChildItem -LiteralPath $InfFolder -Filter '*.inf' -File)) {
        $Text = [IO.File]::ReadAllText($File.FullName)
        if ((-not $AnyVersion -and $Text -notmatch $Version) -or $Text -notmatch $AddService) { continue }
        $Sections = @([regex]::Matches($Text, $Model) | ForEach-Object { $_.Groups[1].Value } | Sort-Object -Unique)
        if ($Sections.Count -ne 1) { continue }
        $Header = '(?im)^\s*\[' + [regex]::Escape($Sections[0] + $Driver.InfSectionExt) + '\]'
        if ($Text -notmatch $Header) { continue }
        [pscustomobject]@{ File = $File; Section = $Sections[0] }
    }
}
# Copies the adapter WinPE runs on into the offline image. For a saved network
# card, $Source is its imported registry copy and $SavedInfHash its driver INF.
function Install-BootNicIdentity([string]$WindowsRoot, [string]$InstanceId, [bool]$PreserveOtherAdapters, [string]$Source = 'SYSTEM\CurrentControlSet', [string]$SavedInfHash) {
    if ($InstanceId -notmatch '^PCI\\[A-Z0-9_&.-]+\\[A-Z0-9_&.-]+$') { return 'The WinPE adapter has no usable PCI instance ID' }
    $ClassGuid = '{4d36e972-e325-11ce-bfc1-08002be10318}'
    $Device = "Enum\$InstanceId"
    $Adapter = Get-ItemProperty "Registry::HKEY_LOCAL_MACHINE\$Source\$Device"
    if ($Adapter.Driver -notmatch ('^' + [regex]::Escape($ClassGuid) + '\\[0-9]{4}$') -or
        $Adapter.Service -notmatch '^[A-Z0-9_.-]+$') { return 'The WinPE adapter has no usable network class or driver service' }
    $Class = "Control\Class\$($Adapter.Driver)"
    $Driver = Get-ItemProperty "Registry::HKEY_LOCAL_MACHINE\$Source\$Class"
    $Guid = [guid]::Empty
    if (-not [guid]::TryParseExact($Driver.NetCfgInstanceId, 'B', [ref]$Guid) -or
        $Driver.InfPath -notmatch '^[A-Z0-9_.-]+\.inf$' -or
        $Driver.NetLuidIndex -le 0) { return 'The WinPE adapter has no usable interface identity or INF' }
    # WinPE and the offline image can publish the same package under different OEM INF names.
    $Hash = $SavedInfHash
    if (-not $Hash) {
        $SourceInf = Join-Path "$env:SystemRoot\INF" $Driver.InfPath
        $Hash = (Get-FileHash -LiteralPath $SourceInf).Hash
    }
    $Candidates = @(Get-ChildItem -LiteralPath "$WindowsRoot\Windows\INF" -Filter 'oem*.inf' -File)
    if ($Driver.InfPath -notmatch '^oem[0-9]+\.inf$') {
        $Candidates = @(Get-Item -LiteralPath "$WindowsRoot\Windows\INF\$($Driver.InfPath)" -ErrorAction SilentlyContinue)
    }
    $MatchingInfs = @($Candidates | Where-Object { (Get-FileHash -LiteralPath $_.FullName).Hash -eq $Hash })
    $InfSection = $null
    if ($MatchingInfs.Count -eq 0) {
        # Windows builds ship one in-box driver under different INF names.
        $Equivalent = @(Find-EquivalentNicInf "$WindowsRoot\Windows\INF" $Driver $Adapter.Service)
        if ($Equivalent.Count -eq 0 -and $SavedInfHash) {
            # The card may come from an image with another Windows build.
            $Equivalent = @(Find-EquivalentNicInf "$WindowsRoot\Windows\INF" $Driver $Adapter.Service -AnyVersion)
        }
        if ($Equivalent.Count -eq 1) {
            $MatchingInfs = @($Equivalent[0].File)
            $InfSection = $Equivalent[0].Section
        }
    }
    if ($MatchingInfs.Count -ne 1) { return 'The offline image lacks a unique matching WinPE driver INF' }

    $Hive = 'DM_INSTALL_NIC'
    Run 'reg.exe' @('load', "HKLM\$Hive", "$WindowsRoot\Windows\System32\config\SYSTEM") 'Load offline NIC SYSTEM hive' | Out-Null
    try {
        $Select = Get-ItemProperty "Registry::HKEY_LOCAL_MACHINE\$Hive\Select"
        if ($Select.Current -ne $Select.Default -or $Select.Current -notin 1..999) { return 'The offline SYSTEM hive has different current and default control sets or an invalid control set' }
        $Target = "$Hive\ControlSet{0:d3}" -f $Select.Current
        $TargetClass = "Control\Class\$ClassGuid"
        $TargetService = Get-ItemProperty "Registry::HKEY_LOCAL_MACHINE\$Target\Services\$($Adapter.Service)" -ErrorAction SilentlyContinue
        if (-not $TargetService -or $TargetService.Type -ne 1 -or $TargetService.Start -ne 0) { return 'The WinPE NIC driver service is missing or is not a boot-start driver in the offline image' }
        if ($SavedInfHash) {
            $Existing = Get-ItemProperty "Registry::HKEY_LOCAL_MACHINE\$Target\$Device" -Name Driver -ErrorAction SilentlyContinue
            if ($Existing.Driver -match ('^' + [regex]::Escape($ClassGuid) + '\\[0-9]{4}$') -and
                (Test-Path "Registry::HKEY_LOCAL_MACHINE\$Target\Control\Class\$($Existing.Driver)")) {
                $script:NicIdentityNote = 'already in the image'
                return $null
            }
        }
        # The adapter the image was installed with owns the TCP/IP bindings the
        # image boots with, so this machine's adapter takes over that interface
        # GUID instead of WinPE's own identity: the address, routes, DNS and
        # firewall profile of the image then apply to the new NIC.
        $Interfaces = "Registry::HKEY_LOCAL_MACHINE\$Target\Services\Tcpip\Parameters\Interfaces"
        $Inherited = @()
        $Candidates = @()
        foreach ($Entry in @(Get-ChildItem "Registry::HKEY_LOCAL_MACHINE\$Target\$TargetClass")) {
            try { $SlotName = $Entry.PSChildName } finally { $Entry.Close() }
            if ($SlotName -notmatch '^[0-9]{4}$') { continue }
            $Candidate = Get-ItemProperty "Registry::HKEY_LOCAL_MACHINE\$Target\$TargetClass\$SlotName"
            $CandidateGuid = [guid]::Empty
            if (-not [guid]::TryParseExact([string]$Candidate.NetCfgInstanceId, 'B', [ref]$CandidateGuid)) { continue }
            # Software adapters (ROOT, SWD) never own the image's boot network.
            if ([string]$Candidate.MatchingDeviceId -notmatch '^(PCI|VMBUS|USB)\\') { continue }
            $CandidateGuid = $CandidateGuid.ToString('B').ToUpperInvariant()
            if (-not (Test-Path "$Interfaces\$CandidateGuid")) { continue }
            if ($Inherited -contains $CandidateGuid) { continue }
            $Inherited += $CandidateGuid
            $Settings = Get-ItemProperty "$Interfaces\$CandidateGuid" -ErrorAction SilentlyContinue
            $Route = @($Settings.DefaultGateway + $Settings.DhcpDefaultGateway) | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
            $Candidates += [pscustomobject]@{ Guid = $CandidateGuid; Slot = [int]$SlotName; Routed = [bool]$Route; Dhcp = [bool]$Settings.EnableDHCP; Hardware = [string]$Candidate.MatchingDeviceId; Lease = [bool]$Settings.DhcpServer; Inf = [string]$Candidate.InfPath }
        }
        # A captured image keeps every adapter it was ever cloned on beside the
        # machine's own NIC, so several bindings do not make the boot network
        # unknowable: take the one the image ran with.
        $Choice = 'the only bound adapter'
        if ($PreserveOtherAdapters) {
            # Reuse an existing interface only for the same PCI instance.
            $ExistingBinding = Get-ItemProperty "Registry::HKEY_LOCAL_MACHINE\$Target\$Device" -Name Driver -ErrorAction SilentlyContinue
            $Inherited = @($Candidates | Where-Object {
                $ExistingBinding.Driver -ieq ('{0}\{1:d4}' -f $ClassGuid, $_.Slot)
            } | ForEach-Object { $_.Guid })
            $Choice = 'the existing PCI instance'
        }
        if ($Inherited.Count -gt 1) {
            $ExistingBinding = Get-ItemProperty "Registry::HKEY_LOCAL_MACHINE\$Target\$Device" -Name Driver -ErrorAction SilentlyContinue
            $ExactSlot = @($Candidates | Where-Object {
                $ExistingBinding.Driver -ieq ('{0}\{1:d4}' -f $ClassGuid, $_.Slot)
            })
            $SameModel = @($Candidates | Where-Object {
                $_.Hardware -ieq $Driver.MatchingDeviceId -and $MatchingInfs.Name -contains $_.Inf
            })
            if ($ExactSlot.Count -eq 1 -or $SameModel.Count -eq 1) {
                $Preferred = if ($ExactSlot.Count -eq 1) { $ExactSlot[0] } else { $SameModel[0] }
                $Inherited = @($Preferred.Guid)
                $Choice = 'the matching PCI adapter'
            }
        }
        if ($Inherited.Count -gt 1) {
            $Routed = @($Candidates | Where-Object { $_.Routed })
            $Leased = @($Candidates | Where-Object { $_.Lease })
            if ($Routed.Count -eq 1) {
                $Inherited = @($Routed[0].Guid)
                $Choice = 'the adapter with a default route'
            } elseif ($Leased.Count -eq 1) {
                $Inherited = @($Leased[0].Guid)
                $Choice = 'the adapter with a DHCP lease'
            } else {
                # First installed slot is the onboard NIC on a captured machine.
                $First = @($Candidates | Sort-Object Slot)[0]
                $Inherited = @($First.Guid)
                $Choice = "the first installed adapter slot $('{0:d4}' -f $First.Slot)"
            }
        }
        # A Windows that was never networked has nothing to inherit, so the
        # adapter takes WinPE's own interface state instead: the firmware iBFT
        # boot needs that registered identity to reach the disk.
        $CopyInterface = $Inherited.Count -eq 0
        if ($CopyInterface -and $SavedInfHash) { return 'The image has no network interface for the saved card' }
        if ($CopyInterface) {
            $NicGuid = $Guid.ToString('B').ToUpperInvariant()
            $Interface = "Control\NetworkSetup2\Interfaces\$NicGuid"
            $Connection = "Control\Network\$ClassGuid\$NicGuid"
            if ($PreserveOtherAdapters -and ((Test-Path "Registry::HKEY_LOCAL_MACHINE\$Target\$Interface") -or
                (Test-Path "Registry::HKEY_LOCAL_MACHINE\$Target\$Connection") -or (Test-Path "$Interfaces\$NicGuid"))) {
                return 'The WinPE interface GUID already belongs to another offline adapter'
            }
            if (-not (Test-Path "Registry::HKEY_LOCAL_MACHINE\$Source\$Interface\Kernel") -or
                -not (Test-Path "Registry::HKEY_LOCAL_MACHINE\$Source\$Interface\Properties") -or
                -not (Test-Path "Registry::HKEY_LOCAL_MACHINE\$Source\$Connection\Connection")) { return 'The WinPE network interface registry state is incomplete' }
        } else {
            $NicGuid = $Inherited[0]
        }
        $script:NicIdentityNote = if ($CopyInterface) { 'registered the WinPE adapter' } else { "inherited $NicGuid from the image, $Choice" }
        $ClassPath = "Registry::HKEY_LOCAL_MACHINE\$Target\$TargetClass"
        $Slots = @(Get-ChildItem $ClassPath | ForEach-Object {
            try { $_.PSChildName } finally { $_.Close() }
        } | Where-Object { $_ -match '^[0-9]{4}$' })
        # A class instance keeps its slot when this machine was onboarded before.
        $ExistingDevice = "Registry::HKEY_LOCAL_MACHINE\$Target\$Device"
        $Slot = $null
        if (Test-Path $ExistingDevice) {
            $ExistingDriver = [string](Get-ItemProperty $ExistingDevice -Name Driver -ErrorAction SilentlyContinue).Driver
            if ($ExistingDriver -match ('^' + [regex]::Escape($ClassGuid) + '\\([0-9]{4})$') -and $Slots -contains $Matches[1]) {
                $Slot = [int]$Matches[1]
            }
        }
        if ($null -eq $Slot) {
            $Slot = 0
            while ($Slots -contains ('{0:d4}' -f $Slot)) { $Slot++ }
            if ($Slot -gt 9999) { return 'The offline network class has no free adapter slot' }
        }
        # The slot this machine already owns is not in the way of its own index.
        $OwnSlot = '{0:d4}' -f $Slot
        $UsedIndices = @($Slots | Where-Object { $_ -ne $OwnSlot } | ForEach-Object {
            (Get-ItemProperty "$ClassPath\$_").NetLuidIndex
        })
        $InterfacesPath = "Registry::HKEY_LOCAL_MACHINE\$Target\Control\NetworkSetup2\Interfaces"
        $UsedIndices += @(Get-ChildItem $InterfacesPath | ForEach-Object {
            try {
                (Get-ItemProperty "$InterfacesPath\$($_.PSChildName)\Kernel" -ErrorAction SilentlyContinue).NetLuidIndex
            } finally { $_.Close() }
        })
        # The interface the image already owns keeps its LUID index: the new
        # class instance is the same network identity, so it follows that index.
        $InheritedKernel = "Registry::HKEY_LOCAL_MACHINE\$Target\Control\NetworkSetup2\Interfaces\$NicGuid\Kernel"
        $InheritedIndex = 0
        if (Test-Path $InheritedKernel) {
            $InheritedIndex = [int](Get-ItemProperty $InheritedKernel -Name NetLuidIndex -ErrorAction SilentlyContinue).NetLuidIndex
        }
        $NetLuidIndex = [int]$Driver.NetLuidIndex
        if ($InheritedIndex -gt 0) {
            $NetLuidIndex = $InheritedIndex
        } else {
            while ($NetLuidIndex -le 0xffffff -and $UsedIndices -contains $NetLuidIndex) { $NetLuidIndex++ }
            if ($NetLuidIndex -gt 0xffffff) { return 'The offline image has no free Ethernet LUID index' }
        }
        $TargetDriver = '{0}\{1:d4}' -f $ClassGuid, $Slot
        # Only the device and its class instance are carried over: the interface
        # state stays the one the image already owns under the inherited GUID.
        $Copies = @(@($Class, "Control\Class\$TargetDriver"), @($Device, $Device))
        if ($CopyInterface) { $Copies += @(@($Interface, $Interface), @($Connection, $Connection)) }
        for ($Index = 0; $Index -lt $Copies.Count; $Index++) {
            $Copy = $Copies[$Index]
            Run 'reg.exe' @('copy', "HKLM\$Source\$($Copy[0])", "HKLM\$Target\$($Copy[1])", '/s', '/f') "Copy boot NIC registry subtree $($Index + 1)" | Out-Null
        }
        $TargetClassPath = "Registry::HKEY_LOCAL_MACHINE\$Target\Control\Class\$TargetDriver"
        Set-ItemProperty $TargetClassPath InfPath $MatchingInfs[0].Name
        if ($InfSection) { Set-ItemProperty $TargetClassPath InfSection $InfSection }
        Set-ItemProperty $TargetClassPath NetCfgInstanceId $NicGuid
        Set-ItemProperty $TargetClassPath NetLuidIndex $NetLuidIndex
        if ($CopyInterface) { Set-ItemProperty "Registry::HKEY_LOCAL_MACHINE\$Target\$Interface\Kernel" NetLuidIndex $NetLuidIndex }
        Set-ItemProperty "Registry::HKEY_LOCAL_MACHINE\$Target\$Device" Driver $TargetDriver
        foreach ($Protocol in @('Tcpip', 'Tcpip6')) {
            $TcpInterface = "$Target\Services\$Protocol\Parameters\Interfaces\$NicGuid"
            Run 'reg.exe' @('add', "HKLM\$TcpInterface", '/v', 'EnableDHCP', '/t', 'REG_DWORD', '/d', '1', '/f') "Enable boot NIC DHCP ($Protocol)" | Out-Null
        }
        return $null
    } finally {
        [GC]::Collect()
        [GC]::WaitForPendingFinalizers()
        Run 'reg.exe' @('unload', "HKLM\$Hive") 'Unload offline NIC SYSTEM hive' | Out-Null
    }
}
function Receive-DriverBundle($Bundle) {
    Remove-Item 'X:\drivers' -Recurse -Force -ErrorAction SilentlyContinue
    New-Item -ItemType Directory -Path 'X:\drivers' -Force | Out-Null
    if (-not $Bundle.driver_bundle_url) { return }
    Receive-WinPeFile $Bundle.driver_bundle_url 'X:\drivers.zip' 'the driver bundle'
    if ((Get-Item 'X:\drivers.zip').Length -ne [Int64]$Bundle.driver_bundle_bytes) { throw 'Driver bundle size does not match the manifest' }
    $Stream = [IO.File]::OpenRead('X:\drivers.zip')
    try { $Actual = ([BitConverter]::ToString([Security.Cryptography.SHA256]::Create().ComputeHash($Stream))).Replace('-','').ToLower() } finally { $Stream.Dispose() }
    if ($Actual -ne $Bundle.driver_bundle_sha256) { throw 'Driver bundle checksum does not match the manifest' }
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    [IO.Compression.ZipFile]::ExtractToDirectory('X:\drivers.zip', 'X:\drivers')
    Remove-Item 'X:\drivers.zip' -Force
}
function Invoke-OfflineAdaptation($BootArm, $Reporter, [bool]$PreferInstalledDrivers) {
    $AdaptRequest = @{
        image_path = $WindowsRoot
        driver_root = 'X:\drivers'
        commit = $true
        boot_arm = $BootArm
        reporter = $Reporter
        prefer_installed_boot_drivers = $PreferInstalledDrivers
    } | ConvertTo-Json -Depth 8 -Compress
    $AdaptRequest | & $Servicer adapt-volume | Set-Content -Path 'X:\adapt-result.json' -Encoding ASCII
    if ($LASTEXITCODE -ne 0) {
        $AdaptDetail = (Get-Content -Raw 'X:\adapt-result.json' -ErrorAction SilentlyContinue)
        if (-not $AdaptDetail) { $AdaptDetail = "servicer exit $LASTEXITCODE" }
        throw "Shared Windows adaptation failed: $AdaptDetail"
    }
    $AdaptResult = Get-Content -Raw 'X:\adapt-result.json' | ConvertFrom-Json
    if ($AdaptResult.ok -ne $true) { throw "Shared Windows adaptation did not commit: $($AdaptResult.error)" }
    $AdaptResult
}
# Adds a card kept on the server: its driver, then the registry entries it had
# in the image it was saved from. The administrator asked for it, so a card that
# cannot be added fails the session.
function Add-SavedNetworkCard($Card) {
    # The card's entries belong to one exact driver. An image that brings it
    # must not get the catalog's versions, which may even exclude each other.
    # Windows publishes an added driver as oemN.inf, only from its driver store.
    $Store = Join-Path $WindowsRoot 'Windows\System32\DriverStore\FileRepository'
    $InImage = @(Get-ChildItem -LiteralPath (Join-Path $WindowsRoot 'Windows\INF') -Filter '*.inf' -File |
        Where-Object { (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash -eq $Card.inf_sha256 } |
        Where-Object { $_.Name -like 'oem*.inf' -or (Test-Path -Path (Join-Path $Store "$($_.Name)_*\$($_.Name)") -PathType Leaf) })
    if ($InImage.Count -gt 0) {
        Receive-DriverBundle @{ driver_bundle_url = $null }
    } else {
        Receive-DriverBundle $Card
    }
    Invoke-OfflineAdaptation $Card.boot_arm $null $true | Out-Null
    Remove-Item "Registry::HKEY_LOCAL_MACHINE\SOFTWARE\DisklessSavedNic" -Recurse -Force -ErrorAction SilentlyContinue
    [IO.File]::WriteAllText('X:\saved-nic.reg', ($Card.registry -replace "`r?`n", "`r`n"), [Text.Encoding]::Unicode)
    Run 'reg.exe' @('import', 'X:\saved-nic.reg') 'Read the saved network card' | Out-Null
    $Reason = Install-BootNicIdentity ($WindowsRoot.TrimEnd('\')) $Card.instance_id $false 'SOFTWARE\DisklessSavedNic' $Card.inf_sha256
    if ($Reason) { throw $Reason }
    Report 'adapting' 82 "Added the saved network card $($Card.name) ($script:NicIdentityNote)"
}
function Get-TargetDisks($Session) {
    $Disks = @($Session | Get-Disk -ErrorAction SilentlyContinue)
    if ($Disks.Count -gt 0) { return $Disks }
    # A disk with no iSCSI session makes the association query terminate, and
    # WinPE can omit the association for a session-owned disk entirely, so
    # identity is checked in order: session association, then the
    # server-issued LUN size.
    $Candidates = @(Get-Disk -ErrorAction SilentlyContinue | Where-Object {
        $_.BusType -eq 'iSCSI' -and $_.Size -eq $ExpectedBytes
    })
    $Disks = @($Candidates | Where-Object {
        @($_ | Get-IscsiSession -ErrorAction SilentlyContinue | Where-Object {
            $_.IsConnected -and $_.TargetNodeAddress -eq $ExpectedIqn -and
            $_.SessionIdentifier -eq $Session.SessionIdentifier
        }).Count -eq 1
    })
    if ($Disks.Count -gt 0) { return $Disks }
    # Size alone cannot tell two iSCSI disks apart, so it only counts while the
    # assigned target is the single connected one.
    $Connected = @(Get-IscsiSession -ErrorAction SilentlyContinue | Where-Object IsConnected)
    if ($Connected.Count -ne 1 -or $Connected[0].TargetNodeAddress -ne $ExpectedIqn) { return }
    $Candidates
}

function Get-ClonePartitionLetter($DiskNumber, $Partition) {
    try { $Current = @(Get-Partition -DiskNumber $DiskNumber -PartitionNumber $Partition.PartitionNumber -ErrorAction Stop) }
    catch { $Current = @() }
    if ($Current.Count -eq 1 -and ([string]$Current[0].DriveLetter) -match '^[A-WYZ]$') { return [string]$Current[0].DriveLetter }
    # StorageWMI can lose the partition after diskpart assigns its letter.
    # Match the legacy WMI partition by disk number and starting offset.
    if ($null -eq $Partition.Offset) { return }
    $Legacy = @(Get-CimInstance Win32_DiskPartition -Filter "DiskIndex = $DiskNumber" -ErrorAction SilentlyContinue |
        Where-Object { [UInt64]$_.StartingOffset -eq [UInt64]$Partition.Offset })
    if ($Legacy.Count -ne 1) { return }
    $Volumes = @(Get-CimAssociatedInstance -InputObject $Legacy[0] -Association Win32_LogicalDiskToPartition -ErrorAction SilentlyContinue)
    if ($Volumes.Count -eq 1 -and $Volumes[0].DeviceID -match '^([A-WYZ]):$') { return $Matches[1] }
}
function Start-WinPeConsole {
    $System32 = Join-Path $env:SystemRoot 'System32'
    $Directory = Join-Path $System32 'diskless-ultravnc'
    $Executable = Join-Path $Directory 'winvnc.exe'
    # The server injects its pinned UltraVNC release through wimboot, which can
    # only place files directly in System32. A WIM built with its own copy in
    # the console directory keeps using that copy.
    if (-not (Test-Path -LiteralPath $Executable -PathType Leaf)) {
        $Injected = @(Get-ChildItem -LiteralPath $System32 -Filter 'diskless-uvnc-*' -File -ErrorAction SilentlyContinue)
        if ($Injected.Count -eq 0) { return }
        New-Item -ItemType Directory -Path $Directory -Force -ErrorAction Stop | Out-Null
        # Copy, never move: WinPE can no longer read a wimboot-injected file
        # once it was moved out of its directory.
        foreach ($File in $Injected) {
            Copy-Item -LiteralPath $File.FullName -Destination (Join-Path $Directory $File.Name.Substring('diskless-uvnc-'.Length)) -Force -ErrorAction Stop
        }
        if (-not (Test-Path -LiteralPath $Executable -PathType Leaf)) {
            Write-Warning 'The boot server did not deliver a usable UltraVNC server; the WinPE console is unavailable'
            return
        }
    }
    if ($Portal -notmatch '^\d{1,3}(\.\d{1,3}){3}$') {
        Write-Warning 'WinPE console requires an IPv4 boot server'
        return
    }
    # UltraVNC expects classic VNC INI password encoding, with a fixed DES key.
    $Des = [System.Security.Cryptography.DES]::Create()
    try {
        $Des.Mode = 'ECB'
        $Des.Padding = 'None'
        $Des.Key = [byte[]]@(232, 74, 214, 96, 196, 114, 26, 224)
        $Encryptor = $Des.CreateEncryptor()
        try {
            $Password = [Text.Encoding]::ASCII.GetBytes('@@VNC_PASSWORD@@')
            $Cipher = $Encryptor.TransformFinalBlock($Password, 0, 8)
            # UltraVNC reads passwd with GetPrivateProfileStruct, which
            # requires a trailing checksum byte: the low byte of the data sum.
            # A wrong checksum reads as no password and refuses every viewer.
            $Checksum = 0
            foreach ($Byte in $Cipher) { $Checksum = ($Checksum + $Byte) -band 0xFF }
            $Encoded = [BitConverter]::ToString([byte[]]($Cipher + [byte]$Checksum)).Replace('-', '')
        } finally { $Encryptor.Dispose() }
    } finally { $Des.Dispose() }
    @"
[ultravnc]
passwd=$Encoded
[admin]
UseRegistry=0
AuthRequired=1
MSLogonRequired=0
SocketConnect=1
AutoPortSelect=0
PortNumber=5900
HTTPConnect=0
FileTransferEnabled=0
InputsEnabled=1
AuthHosts=-:+${Portal}:
QuerySetting=2
AllowProperties=0
[poll]
PollFullScreen=1
EnableDriver=0
"@ | Set-Content -LiteralPath (Join-Path $Directory 'ultravnc.ini') -Encoding Ascii -ErrorAction Stop
    New-Item -ItemType File -Path (Join-Path $Directory 'ultravnc.portable') -Force -ErrorAction Stop | Out-Null
    # The WinPE firewall drops inbound connections. Admit the console port from
    # the boot server only; UltraVNC enforces the same source in AuthHosts.
    # WinPE ships netsh without its advfirewall context, so the rule goes
    # through the firewall's COM interface.
    try {
        $Rule = New-Object -ComObject HNetCfg.FWRule
        $Rule.Name = 'DisklessWinPEConsole'
        $Rule.Protocol = 6
        $Rule.LocalPorts = '5900'
        $Rule.RemoteAddresses = $Portal
        $Rule.Direction = 1
        $Rule.Action = 1
        $Rule.Profiles = 0x7fffffff
        $Rule.Enabled = $true
        (New-Object -ComObject HNetCfg.FwPolicy2).Rules.Add($Rule)
    } catch {
        Write-Warning "Could not open TCP 5900 in the WinPE firewall; the console may be unreachable: $($_.Exception.Message)"
    }
    Start-Process -FilePath $Executable -ArgumentList '-run' -WorkingDirectory $Directory -PassThru -ErrorAction Stop
}
$WinPeConsole = $null
if (($OperatorGui -or $OfferGui) -and -not $AdaptExisting) { throw 'The GUI requires a private adaptation clone' }
if (-not $OperatorGui) {
    try { $WinPeConsole = Start-WinPeConsole }
    catch { Write-Warning 'Could not start the optional WinPE console' }
}
try {
    $Gui = Join-Path $PSScriptRoot 'diskless-windows-servicer-gui.exe'
    if ($OfferGui -and (Test-Path -LiteralPath $Gui -PathType Leaf)) {
        Start-Process -FilePath $Gui -Wait
        return
    }
    if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64') { throw 'Windows unattended installation requires amd64 WinPE' }
    if ($OperatorGui) {
        Report 'installing' 10 'Connecting to the authorized iSCSI adaptation target'
    }
    foreach ($Command in @('Get-IscsiSession', 'Get-IscsiConnection', 'Get-Disk', 'Initialize-Disk', 'New-Partition', 'Format-Volume')) {
        if (-not (Get-Command $Command -ErrorAction SilentlyContinue)) { throw "Dedicated WinPE requires WinPE-StorageWMI and PowerShell: $Command unavailable" }
    }
    $Servicer = 'X:\Windows\System32\diskless-windows-servicer.exe'
    New-Item -ItemType Directory -Path 'X:\drivers' -Force | Out-Null
    # A WinPE image without the client's boot NIC driver has no adapter at all,
    # so the installer's own iSCSI login fails and every later lookup fails.
    # Name that cause before logging in or waiting on storage.
    if (@(Get-CimInstance Win32_NetworkAdapter -ErrorAction SilentlyContinue | Where-Object { $_.PhysicalAdapter }).Count -eq 0) {
        throw 'WinPE has no physical network adapter; build the installer image with the client boot NIC driver'
    }
    # WinPE booted without the firmware iSCSI disk; log in to the session
    # target now so the next operation can use it.
    Connect-Target $ExpectedIqn $Portal
    # The session this installer logged in to must identify the disk; local
    # SATA/NVMe disks never qualify.
    $Sessions = @(Get-IscsiSession | Where-Object TargetNodeAddress -EQ $ExpectedIqn)
    if ($Sessions.Count -ne 1) { throw 'Expected exactly one assigned iSCSI target session' }
    # Prefer the firmware iBFT boot NIC when present, then the server-bound
    # client MAC. The installer WIM boots without a SAN hook, so some firmware
    # has no iBFT; keep the iSCSI initiator address and sole-adapter lookup as
    # the fallback. The final MAC check below still enforces the server binding.
    $IbftMac = Get-FirmwareIbftMac $Servicer
    $ExpectedMac = ConvertTo-NormalizedMac $ExpectedBootMac
    $BootAdapters = @()
    if ($IbftMac) {
        $BootAdapters = @(Find-PhysicalAdapterByMac $IbftMac)
        if ($BootAdapters.Count -gt 1) { throw 'The firmware iBFT boot MAC matches multiple physical network adapters' }
        if ($BootAdapters.Count -eq 0) { Write-Warning "Firmware iBFT boot NIC $IbftMac is not present; falling back to the bound MAC or iSCSI session" }
    }
    if ($BootAdapters.Count -eq 0 -and $ExpectedMac) {
        $BootAdapters = @(Find-PhysicalAdapterByMac $ExpectedMac)
        if ($BootAdapters.Count -gt 1) { throw 'The server-bound boot MAC matches multiple physical network adapters' }
        if ($BootAdapters.Count -eq 0) { Write-Warning "Server-bound boot NIC $ExpectedMac is not present; falling back to the iSCSI session" }
    }
    if ($BootAdapters.Count -eq 0) {
        # Use the iSCSI initiator address to identify the boot adapter.
        # PNPDeviceID is an instance path; DISM boot arming needs HardwareID and
        # CompatibleID values to build a valid CriticalDeviceDatabase key.
        # A logged-out session has no connection objects, and the association
        # query then throws instead of returning nothing. Treat that as a
        # reachability failure so the operator sees the real cause.
        try {
            $BootConnections = @(Get-IscsiConnection -IscsiSession $Sessions[0] -ErrorAction Stop | Where-Object { $_.InitiatorAddress })
        } catch {
            $BootConnections = @()
        }
        # A login that follows the default route reports the unspecified address
        # 0.0.0.0 instead of the boot NIC address. Treating that as an address
        # matches no adapter and drops the installer into the unconnected-session
        # failure even though the target is logged in and connected.
        $InitiatorAddresses = @($BootConnections | Select-Object -ExpandProperty InitiatorAddress -Unique |
            Where-Object { $_ -and $_ -ne '0.0.0.0' -and $_ -ne '::' })
        if ($InitiatorAddresses.Count -gt 1) { throw 'Expected one iSCSI boot NIC address' }
        if ($InitiatorAddresses.Count -eq 1) {
            $BootConfigs = @(Get-CimInstance Win32_NetworkAdapterConfiguration | Where-Object { $_.IPEnabled -and $_.IPAddress -contains $InitiatorAddresses[0] })
        } else {
            # A session logged in by the installer can omit the initiator address,
            # so the only addressed physical adapter identifies the boot NIC.
            $BootConfigs = @(Get-CimInstance Win32_NetworkAdapterConfiguration | Where-Object { $_.IPEnabled -and $_.IPAddress })
        }
        if ($BootConfigs.Count -ne 1) { throw 'The assigned iSCSI target has no connected session; check the WinPE boot NIC address and network' }
        $BootAdapters = @(Get-CimInstance Win32_NetworkAdapter | Where-Object { $_.Index -eq $BootConfigs[0].Index -and $_.PhysicalAdapter -and $_.PNPDeviceID })
        if ($BootAdapters.Count -ne 1) { throw 'The iSCSI boot address does not identify one physical PnP adapter' }
    }
    $BootDevices = @(Get-CimInstance Win32_PnPEntity -Filter "ClassGuid='{4d36e972-e325-11ce-bfc1-08002be10318}'" | Where-Object { $_.PNPDeviceID -eq $BootAdapters[0].PNPDeviceID })
    if ($BootDevices.Count -ne 1) { throw 'The iSCSI boot adapter has no unique network PnP device' }
    $NicIds = @(@($BootDevices[0].HardwareID) + @($BootDevices[0].CompatibleID) | Where-Object { $_ } | Select-Object -Unique)
    if (-not $NicIds) { throw 'The iSCSI boot adapter has no PnP hardware or compatible IDs' }
    $NicMac = ConvertTo-NormalizedMac $BootAdapters[0].MACAddress
    if (-not $NicMac) { throw 'The selected boot adapter has no valid MAC address' }
    if ($ExpectedMac -and $NicMac -ne $ExpectedMac) {
        throw "The selected boot NIC MAC $NicMac does not match the server-bound client MAC $ExpectedMac"
    }
    $SessionDisks = @(Get-TargetDisks $Sessions[0])
    $Disks = @($SessionDisks | Where-Object { $_.BusType -eq 'iSCSI' -and $_.Size -eq $ExpectedBytes })
    for ($Attempt = 0; $Disks.Count -eq 0 -and $Attempt -lt 18; $Attempt++) {
        Start-Sleep -Seconds 5
        Update-HostStorageCache
        $Sessions = @(Get-IscsiSession | Where-Object TargetNodeAddress -EQ $ExpectedIqn)
        if ($Sessions.Count -gt 1) { throw 'Expected exactly one assigned iSCSI target session' }
        if ($Sessions.Count -eq 0) {
            $SessionDisks = @()
            continue
        }
        $SessionDisks = @(Get-TargetDisks $Sessions[0])
        $Disks = @($SessionDisks | Where-Object { $_.BusType -eq 'iSCSI' -and $_.Size -eq $ExpectedBytes })
    }
    if ($Disks.Count -ne 1) {
        $Seen = ($SessionDisks | ForEach-Object { "Disk$($_.Number):BusType=$($_.BusType),Size=$($_.Size),IsBoot=$($_.IsBoot),IsSystem=$($_.IsSystem)" }) -join '; '
        throw "Expected exactly one iSCSI disk with recorded size $ExpectedBytes, found $($Disks.Count) (session disks: $Seen)"
    }
    if ($Disks[0].IsBoot -or $Disks[0].IsSystem) { throw 'Refusing a boot or system disk' }
    # Fail before fetching Setup payload or clearing a disk if firmware identity differs.
    $Firmware = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control').PEFirmwareType
    if ($Firmware -ne 2) { throw 'Windows unattended installation requires UEFI amd64' }
    $Disk = $Disks[0]
    Report 'installing' 10 'Verified target IQN, iSCSI bus, UEFI and exact disk size'
    # A WinPE image built on a machine with StorageDevicePolicies\WriteProtect=1
    # marks every disk read-only, and diskpart then refuses even `online disk`
    # (0x80042811). Clear the boot session policy before any disk state change.
    $StoragePolicies = 'HKLM:\SYSTEM\CurrentControlSet\Control\StorageDevicePolicies'
    try {
        if (-not (Test-Path $StoragePolicies)) { New-Item -Path $StoragePolicies -Force | Out-Null }
        New-ItemProperty -Path $StoragePolicies -Name WriteProtect -Value 0 -PropertyType DWord -Force | Out-Null
    } catch { throw "Could not clear the WinPE storage write-protect policy: $($_.Exception.Message)" }
    if ($AdaptExisting) {
        # Windows can mark the populated session LUN critical and reject even
        # no-op StorageWMI state changes with "Not Supported", so bring the disk
        # online through diskpart, which drives the same storage stack reliably
        # in WinPE. A failure names the step instead of the raw provider error.
        # diskpart rejects a no-op (for example `online disk` on an online
        # disk), so issue only the command the current state needs.
        try {
            if ((Get-Disk -Number $Disk.Number).IsReadOnly) {
                $Online = "select disk $($Disk.Number)`r`nattributes disk clear readonly"
                Set-Content -LiteralPath 'X:\adapt-online.txt' -Value $Online -Encoding Ascii
                Run 'diskpart.exe' @('/s', 'X:\adapt-online.txt')
            }
            if ((Get-Disk -Number $Disk.Number).IsOffline) {
                $Online = "select disk $($Disk.Number)`r`nonline disk"
                Set-Content -LiteralPath 'X:\adapt-online.txt' -Value $Online -Encoding Ascii
                Run 'diskpart.exe' @('/s', 'X:\adapt-online.txt')
            }
            $AdaptDisk = Get-Disk -Number $Disk.Number
            if ($AdaptDisk.IsOffline -or $AdaptDisk.IsReadOnly) {
                throw "the clone disk is still offline or read-only (offline=$($AdaptDisk.IsOffline), readonly=$($AdaptDisk.IsReadOnly))"
            }
        } catch { throw "Could not bring the private clone disk online: $($_.Exception.Message)" }
        # Read the partition table immediately after the disk comes online:
        # a diskpart rescan or sleep here can hide the partitions from WMI.
        $AdaptPartitions = @()
        try { $AdaptPartitions = @(Get-Partition -DiskNumber $Disk.Number) } catch { $AdaptPartitions = @() }
        if ($AdaptPartitions.Count -eq 0) {
            try { $AdaptPartitions = @(Get-Partition | Where-Object { $_.DiskNumber -eq $Disk.Number }) } catch { $AdaptPartitions = @() }
        }
        if ($AdaptPartitions.Count -eq 0) {
            Start-Sleep -Seconds 3
            Update-HostStorageCache
            try { $AdaptPartitions = @(Get-Partition -DiskNumber $Disk.Number) } catch { $AdaptPartitions = @() }
        }
        # Defined here, in the only path that calls it, so the helper exists
        # only where the StorageWMI enumeration fallback is needed.
        function Get-DiskpartPartitions($DiskNumber) {
            # StorageWMI can enumerate zero MSFT_Partition objects for the session-owned
            # iSCSI disk in WinPE while partmgr still sees its table: Get-Disk and
            # Get-Volume work, but Get-Partition returns nothing (verified against a
            # live LIO-backed clone). diskpart's `list partition` is authoritative for
            # numbering and types, and legacy Win32_DiskPartition supplies exact
            # offsets and sizes for the partitions it exposes (it omits MSR), so this
            # synthesizes the MSFT_Partition shape the adaptation loop consumes.
            # Matching is by nearest starting offset within a few MiB: Windows-created
            # GPT layouts are MiB-aligned and the MSR gap to its neighbours is larger.
            try {
                $Script = "select disk $DiskNumber`r`nlist partition"
                Set-Content -LiteralPath 'X:\adapt-listpart.txt' -Value $Script -Encoding Ascii
                Remove-Item -LiteralPath 'X:\adapt-listpart.log' -Force -ErrorAction SilentlyContinue
                & 'diskpart.exe' '/s' 'X:\adapt-listpart.txt' *> 'X:\adapt-listpart.log'
                if ($LASTEXITCODE -ne 0) { return @() }
                $Units = @{ 'KB' = 1024; 'MB' = 1048576; 'GB' = 1073741824; 'TB' = 1099511627776 }
                $Legacy = @(Get-CimInstance Win32_DiskPartition -Filter "DiskIndex = $DiskNumber" -ErrorAction SilentlyContinue)
                $MatchedIds = @()
                $Partitions = @()
                foreach ($Line in @(Get-Content -LiteralPath 'X:\adapt-listpart.log' -ErrorAction SilentlyContinue)) {
                    if ($Line -notmatch '^\s*Partition\s+(\d+)\s+(\S+)\s+(\d+(?:[.,]\d+)?)\s+(KB|MB|GB|TB)\s+(\d+(?:[.,]\d+)?)\s+(KB|MB|GB|TB)\s*$') { continue }
                    $Number = [int]$Matches[1]
                    $Type = $Matches[2]
                    $DisplaySize = [UInt64]([Double]($Matches[3] -replace ',', '.') * $Units[$Matches[4]])
                    $DisplayOffset = [UInt64]([Double]($Matches[5] -replace ',', '.') * $Units[$Matches[6]])
                    if ($Type -eq 'Primary') { $Type = 'Basic' }
                    $Best = $null
                    $BestDiff = $null
                    foreach ($Candidate in $Legacy) {
                        if ($MatchedIds -contains $Candidate.DeviceID) { continue }
                        $CandidateOffset = [UInt64]$Candidate.StartingOffset
                        $Diff = if ($DisplayOffset -ge $CandidateOffset) { $DisplayOffset - $CandidateOffset } else { $CandidateOffset - $DisplayOffset }
                        if ($null -eq $BestDiff -or $Diff -lt $BestDiff) { $BestDiff = $Diff; $Best = $Candidate }
                    }
                    $Size = $DisplaySize
                    $Offset = $DisplayOffset
                    if ($Best -and $BestDiff -le 4MB) {
                        $MatchedIds += $Best.DeviceID
                        $Size = [UInt64]$Best.Size
                        $Offset = [UInt64]$Best.StartingOffset
                    }
                    $Partitions += [PSCustomObject]@{
                        DiskNumber = [int]$DiskNumber
                        PartitionNumber = $Number
                        Type = $Type
                        Size = $Size
                        Offset = $Offset
                        DriveLetter = $null
                        AccessPaths = @()
                    }
                }
                $Partitions
            } catch { @() }
        }

        if ($AdaptPartitions.Count -eq 0) {
            # StorageWMI may never publish MSFT_Partition for this disk in
            # WinPE (see Get-DiskpartPartitions); fall back to diskpart plus
            # legacy WMI so the letter-assignment loop below can still run.
            $AdaptPartitions = @(Get-DiskpartPartitions $Disk.Number)
        }
        if ($AdaptPartitions.Count -eq 0) { throw "Could not enumerate the private clone partitions: no MSFT_Partition objects found for disk $($Disk.Number)" }
        # (automount + cycle removed: they hide the partitions from WMI after
        # the offline/online cycle, which breaks Get-Partition. Test on VM first.)
        # (cycle removed: it hides partitions from WMI. Clone disk identity
        # unchanged since the online check above.)
        $Candidates = @()
        # StorageWMI also refuses to mount a populated SAN partition into a
        # folder on the WinPE RAM disk (Add-PartitionAccessPath returns "Not
        # Supported"), so a temporary drive letter identifies the Windows root.
        $MountErrors = @()
        # Enumerate partitions only through the exact session-owned clone disk.
        foreach ($Partition in $AdaptPartitions) {
            if ($Partition.Type -eq 'Reserved' -or $Partition.Type -eq 'System') { continue }
            $Root = $null
            # A volume that just came online can need a few seconds before it
            # accepts an access path, so each method is retried.
            for ($Attempt = 1; $Attempt -le 3 -and -not $Root; $Attempt++) {
                if ($Attempt -gt 1) { Start-Sleep -Seconds 5; Update-HostStorageCache }
                $Current = @()
                try { $Current = @(Get-Partition -DiskNumber $Disk.Number -PartitionNumber $Partition.PartitionNumber) } catch { $Current = @() }
                if ($Current.Count -eq 1 -and ([string]$Current[0].DriveLetter) -match '^[A-WYZ]$') {
                    $Root = "$($Current[0].DriveLetter):\"
                    break
                }
                # A letter that another volume already holds makes diskpart
                # reject the assignment, so let diskpart pick a free letter and
                # read it back instead of naming one. diskpart writes its own
                # reason to the log; the exit code alone hides the cause.
                $Script = "select disk $($Disk.Number)`r`nselect partition $($Partition.PartitionNumber)`r`nassign"
                Set-Content -LiteralPath 'X:\adapt-assign.txt' -Value $Script -Encoding Ascii
                Remove-Item -LiteralPath 'X:\adapt-assign.log' -Force -ErrorAction SilentlyContinue
                & 'diskpart.exe' '/s' 'X:\adapt-assign.txt' *> 'X:\adapt-assign.log'
                $Code = $LASTEXITCODE
                if ($Code -eq 0) {
                    # The storage providers can take time to publish the assigned letter.
                    Start-Sleep -Seconds 5
                    $Letter = Get-ClonePartitionLetter $Disk.Number $Partition
                    if ($Letter) {
                        $Root = "$($Letter):\"
                        break
                    }
                }
                if ($Code -ne 0) {
                    $Reason = @(Get-Content -LiteralPath 'X:\adapt-assign.log' -ErrorAction SilentlyContinue |
                        Where-Object { $_ -match '\S' -and $_ -notmatch '^(Microsoft DiskPart|Copyright|On computer|DISKPART>)' } |
                        Select-Object -Last 2) -join ' '
                    $MountErrors += "p$($Partition.PartitionNumber) diskpart assign exit $Code $Reason"
                }
                # StorageWMI is the second path; it reports a provider status
                # instead of a diskpart exit code.
                try {
                    Add-PartitionAccessPath -DiskNumber $Disk.Number -PartitionNumber $Partition.PartitionNumber -AssignDriveLetter -ErrorAction Stop
                    $Current = @()
                    try { $Current = @(Get-Partition -DiskNumber $Disk.Number -PartitionNumber $Partition.PartitionNumber) } catch { $Current = @() }
                    if ($Current.Count -eq 1 -and ([string]$Current[0].DriveLetter) -match '^[A-WYZ]$') {
                        $Root = "$($Current[0].DriveLetter):\"
                        break
                    }
                } catch { $MountErrors += "p$($Partition.PartitionNumber) access path: $($_.Exception.Message)" }
                # A named free letter is the third path.
                $Used = @(Get-Partition -ErrorAction SilentlyContinue | Where-Object { $_.DriveLetter } | ForEach-Object { [string]$_.DriveLetter })
                # StorageWMI may not see any partition letter in WinPE, but the
                # filesystem drives that exist (X:, the automounted clone, ...)
                # still occupy their letters.
                $Used += @(Get-PSDrive -PSProvider FileSystem -ErrorAction SilentlyContinue | ForEach-Object { [string]$_.Name })
                $Free = @([char[]]'DEFGHIJKLMNOPQRSTUVWYZ' | Where-Object { $Used -notcontains [string]$_ } | Select-Object -First 1)
                if ($Free.Count -eq 1) {
                    try {
                        Set-Partition -DiskNumber $Disk.Number -PartitionNumber $Partition.PartitionNumber -NewDriveLetter $Free[0] -ErrorAction Stop
                        if ((Get-ClonePartitionLetter $Disk.Number $Partition) -eq $Free[0]) {
                            $Root = "$($Free[0]):\"
                            break
                        }
                    } catch { $MountErrors += "p$($Partition.PartitionNumber) letter $($Free[0]): $($_.Exception.Message)" }
                }
                # A volume that no letter reaches still mounts into a folder on
                # the WinPE RAM disk, which needs no letter.
                $VolumePath = @($Current | ForEach-Object { $_.AccessPaths } | Where-Object { $_ -like '\\?\Volume*' } | Select-Object -First 1)
                if ($VolumePath) {
                    $Folder = "X:\adapt\p$($Partition.PartitionNumber)"
                    try {
                        New-Item -ItemType Directory -Path $Folder -Force | Out-Null
                        Run 'mountvol.exe' @($Folder, $VolumePath[0])
                        $Root = "$Folder\"
                        break
                    } catch { $MountErrors += "p$($Partition.PartitionNumber) mountvol: $($_.Exception.Message)" }
                }
            }
            if ($Root -and (Test-Path "${Root}Windows\System32\config\SYSTEM" -PathType Leaf) -and (Test-Path "${Root}Windows\System32\ntoskrnl.exe" -PathType Leaf)) {
                $Candidates += [pscustomobject]@{ Root = $Root; PartitionNumber = $Partition.PartitionNumber }
            }
        }
        if ($Candidates.Count -ne 1) {
            $Table = ($AdaptPartitions | ForEach-Object { "p$($_.PartitionNumber):$($_.Type),$($_.Size),letter=$($_.DriveLetter)" }) -join '; '
            $Volumes = @()
            if (Get-Command Get-Volume -ErrorAction SilentlyContinue) {
                $Volumes = @(Get-Volume -ErrorAction SilentlyContinue | ForEach-Object { "$($_.DriveLetter)/$($_.FileSystemType)/$($_.HealthStatus)/$($_.Size)" })
            }
            $Detail = ''
            if ($MountErrors.Count) { $Detail = " (mount errors: $($MountErrors -join '; '))" }
            if ($Volumes.Count) { $Detail += " (volumes: $($Volumes -join '; '))" }
            throw "Expected exactly one existing Windows partition on the private clone$Detail (partitions: $Table)"
        }
        $WindowsRoot = $Candidates[0].Root
        $WindowsPartitionNumber = $Candidates[0].PartitionNumber
    } else {
    if ($CaptureWindows) {
        # Only a single Windows installation on an internal disk is eligible.
        # The capture source is read through its existing WinPE drive letter.
        $CaptureSources = @(foreach ($LocalDisk in Get-Disk) {
            if ($LocalDisk.Number -eq $Disk.Number -or $LocalDisk.IsOffline -or
                [string]$LocalDisk.BusType -notin @('SATA', 'ATA', 'NVMe', 'SAS', 'RAID')) { continue }
            foreach ($Partition in Get-Partition -DiskNumber $LocalDisk.Number) {
                $Letter = [string]$Partition.DriveLetter
                if ($Letter -notmatch '^[A-WYZ]$') { continue }
                $Root = "${Letter}:\"
                if (Test-Path -LiteralPath (Join-Path $Root 'Windows\System32\config\SYSTEM') -PathType Leaf) {
                    [pscustomobject]@{ DiskNumber = $LocalDisk.Number; Letter = $Letter; Root = $Root }
                }
            }
        })
        if ($CaptureSources.Count -ne 1) { throw 'Capture needs exactly one accessible Windows installation on an internal disk' }
        $CaptureSource = $CaptureSources[0]
        $Volume = Get-Volume -DriveLetter $CaptureSource.Letter
        if ($Volume.FileSystem -ne 'NTFS' -or $Volume.Size -le 0) { throw 'Capture requires an accessible NTFS Windows volume' }
        $UsedBytes = $Volume.Size - $Volume.SizeRemaining
        if ($UsedBytes -le 0 -or $ExpectedBytes -lt (2 * $UsedBytes + 2GB)) {
            throw 'The capture draft must hold twice the used space on the source Windows volume plus 2 GiB'
        }
    } else {
        # Confirm the image is served before the first destructive instruction. The
        # image itself cannot be staged on X: because WinPE's RAM disk is sized from
        # boot.wim and has far less free space than a Windows image, so it is
        # downloaded to the new Windows volume that was just sized for it.
        try { $Available = Invoke-WebRequest -UseBasicParsing -Method Head -Uri "$Base/install.wim" }
        catch { throw "install.wim is unavailable, refusing to repartition the target: $($_.Exception.Message)" }
        if ($Available.StatusCode -ne 200) { throw "install.wim is unavailable, refusing to repartition the target ($($Available.StatusCode))" }
        $ImageBytes = [Int64]([string]@($Available.Headers['Content-Length'])[0])
        if ($ImageBytes -le 0) { throw 'install.wim has no size, refusing to repartition the target' }
    }
@@ANSWER_FILE_DOWNLOAD@@
    $UsedLetters = @(
        Get-PSDrive -PSProvider FileSystem | ForEach-Object { $_.Name }
        Get-Volume | ForEach-Object { [string]$_.DriveLetter }
    )
    $FreeLetters = @(('E','F','G','H','I','J','K','L','M','N','O','P','Q','R','S','T','U','V','W','Y','Z') | Where-Object { $_ -notin $UsedLetters })
    if ($FreeLetters.Count -lt 2) { throw 'Installation needs two free WinPE drive letters for the private draft' }
    $EspDrive = $FreeLetters[0]
    $WindowsDrive = $FreeLetters[1]
    $Again = @(Get-TargetDisks $Sessions[0] | Where-Object { $_.Number -eq $Disk.Number -and $_.BusType -eq 'iSCSI' -and $_.Size -eq $ExpectedBytes })
    if ($Again.Count -ne 1 -or $Again[0].IsBoot -or $Again[0].IsSystem) { throw 'Target identity changed before partition' }
    $Disk | Set-Disk -IsOffline $false
    $Disk | Set-Disk -IsReadOnly $false
    # PowerShell StorageWMI's New-Partition fails with "Object Not Found."
    # (StorageWMI 8) on iSCSI-backed disks in WinPE, so partitioning is done
    # with diskpart, which drives the same storage stack reliably.
    $DpScript = @(
        "select disk $($Disk.Number)",
        'clean',
        'convert gpt',
        'create partition efi size=260',
        'format fs=fat32 quick',
        "assign letter=$EspDrive",
        'create partition msr size=16',
        'create partition primary',
        'format fs=ntfs quick',
        "assign letter=$WindowsDrive"
    ) -join "`r`n"
    Set-Content -LiteralPath 'X:\diskpart.txt' -Value $DpScript -Encoding Ascii
    Run 'diskpart.exe' @('/s', 'X:\diskpart.txt')
    $WindowsRoot = "${WindowsDrive}:\"
    function Test-DriveOnDisk($Letter, $DiskNumber) {
        $Partitions = @(Get-Partition -DriveLetter $Letter -ErrorAction SilentlyContinue)
        if ($Partitions.Count -eq 1) { return $Partitions[0].DiskNumber -eq $DiskNumber }
        # StorageWMI can temporarily miss iSCSI partitions in WinPE.
        $Volume = Get-CimInstance Win32_LogicalDisk -Filter "DeviceID = '${Letter}:'" -ErrorAction SilentlyContinue
        if (-not $Volume) { return $false }
        $Partitions = @(Get-CimAssociatedInstance -InputObject $Volume -ResultClassName Win32_DiskPartition -ErrorAction SilentlyContinue)
        return $Partitions.Count -eq 1 -and $Partitions[0].DiskIndex -eq $DiskNumber
    }
    if (-not (Test-DriveOnDisk $WindowsDrive $Disk.Number) -or
        -not (Test-DriveOnDisk $EspDrive $Disk.Number)) {
        throw 'Private draft drive letters do not belong to the target disk'
    }
    if ($CaptureWindows) {
        if (-not (Test-DriveOnDisk $CaptureSource.Letter $CaptureSource.DiskNumber)) {
            throw 'Capture source drive letter changed'
        }
        $Scratch = Join-Path $WindowsRoot ("diskless-capture-" + [Guid]::NewGuid().ToString('N'))
        $ImagePath = Join-Path $Scratch 'capture.wim'
        New-Item -ItemType Directory -Path $Scratch | Out-Null
        Report 'installing' 35 'Capturing the local Windows volume into the private draft'
        Invoke-DismWithProgress @('/Capture-Image',"/ImageFile:$ImagePath","/CaptureDir:$($CaptureSource.Root)",'/Name:Captured Windows','/Compress:fast',"/ScratchDir:$Scratch",'/Verify') 35 49 'Capturing the local Windows volume'
        Report 'installing' 50 'Applying the captured Windows volume to the private draft'
    } else {
        Report 'installing' 35 ('Assigned target partitioned; downloading and applying Windows image index ' + $ImageIndex)
        $ImagePath = Join-Path $WindowsRoot 'install.wim'
        $Scratch = Join-Path $WindowsRoot 'dism-scratch'
        New-Item -ItemType Directory -Path $Scratch -Force | Out-Null
        Receive-WindowsImage "$Base/install.wim" $ImagePath $ImageBytes
        $Received = (Get-Item -LiteralPath $ImagePath).Length
        if ($Received -ne $ImageBytes) { throw "install.wim download is incomplete: $Received of $ImageBytes bytes" }
    }
    $ApplyFrom = if ($CaptureWindows) { 50 } else { 55 }
    Invoke-DismWithProgress @('/Apply-Image',"/ImageFile:$ImagePath","/Index:$ImageIndex","/ApplyDir:$WindowsRoot","/ScratchDir:$Scratch",'/Verify') $ApplyFrom 77 'Copying Windows to the disk'
    # The staged image and DISM scratch are not part of the installed system.
    Remove-Item $ImagePath -Force
    Remove-Item $Scratch -Recurse -Force
    # Keep the iBFT boot-start storage path enabled in the deployed operating system.
    Run 'reg.exe' @('load','HKLM\DM_INSTALL_SYSTEM',"${WindowsRoot}Windows\System32\config\SYSTEM")
    try {
        $Select = (Get-ItemProperty 'Registry::HKEY_LOCAL_MACHINE\DM_INSTALL_SYSTEM\Select').Default
        $ControlSet = 'ControlSet{0:d3}' -f $Select
        foreach ($Service in @('iScsiPrt')) {
            $Key = "Registry::HKEY_LOCAL_MACHINE\DM_INSTALL_SYSTEM\$ControlSet\Services\$Service"
            if (-not (Test-Path $Key)) { throw "Windows source lacks required $Service service" }
            $ServiceType = (Get-ItemProperty -Path $Key -Name Type).Type
            if ($ServiceType -ne 1 -and $ServiceType -ne 2) { throw "$Service is not a driver service" }
            Set-ItemProperty $Key Start 0
        }
        if ($CaptureWindows) {
            # The captured SYSTEM hive still maps C: to the physical source.
            $LiveMappings = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('SYSTEM\MountedDevices')
            if (-not $LiveMappings) { throw 'WinPE did not record the source and draft volume identities' }
            try {
                $SourceMapping = $LiveMappings.GetValue("\DosDevices\$($CaptureSource.Letter):")
                $DraftMapping = $LiveMappings.GetValue("\DosDevices\${WindowsDrive}:")
            } finally { $LiveMappings.Dispose() }
            if ($SourceMapping -isnot [byte[]] -or $DraftMapping -isnot [byte[]]) {
                throw 'WinPE did not record the source and draft volume identities'
            }
            $DraftMappings = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('DM_INSTALL_SYSTEM\MountedDevices', $true)
            if (-not $DraftMappings) { throw 'The captured Windows volume has no saved drive mappings' }
            try {
                $OriginalSystem = $DraftMappings.GetValue('\DosDevices\C:')
                if ($OriginalSystem -isnot [byte[]] -or
                    [Convert]::ToBase64String($OriginalSystem) -ne [Convert]::ToBase64String($SourceMapping)) {
                    throw 'Capture requires Windows installed as C: on the source volume'
                }
                $DraftMappings.SetValue('\DosDevices\C:', $DraftMapping, [Microsoft.Win32.RegistryValueKind]::Binary)
            } finally { $DraftMappings.Dispose() }
        }
    } finally { [GC]::Collect(); Run 'reg.exe' @('unload','HKLM\DM_INSTALL_SYSTEM') }
    Run 'bcdboot.exe' @("${WindowsRoot}Windows",'/s',"${EspDrive}:",'/f','UEFI')
    }
    if ($RawCapture) {
        # The raw copy has new GPT IDs so the physical source can stay connected.
        # Rebind Windows C: and build a BCD store against the draft partitions.
        $Partitions = @(Get-Partition -DiskNumber $Disk.Number)
        $Esp = @($Partitions | Where-Object { [string]$_.GptType -eq '{c12a7328-f81f-11d2-ba4b-00a0c93ec93b}' })
        if ($Esp.Count -ne 1 -or $WindowsPartitionNumber -eq $Esp[0].PartitionNumber) {
            throw 'The captured draft must have exactly one EFI partition and a verified Windows volume'
        }
        $EspDrive = [string]$Esp[0].DriveLetter
        if ($EspDrive -notmatch '^[A-WYZ]$') {
            $UsedLetters = @(Get-PSDrive -PSProvider FileSystem | ForEach-Object { $_.Name })
            $EspDrive = ('E','F','G','H','I','J','K','L','M','N','O','P','Q','R','S','T','U','V','W','Y','Z' |
                Where-Object { $_ -notin $UsedLetters } | Select-Object -First 1)
            if (-not $EspDrive) { throw 'No drive letter is free for the captured EFI partition' }
            $DiskPart = @("select disk $($Disk.Number)", "select partition $($Esp[0].PartitionNumber)", "assign letter=$EspDrive")
            Set-Content -LiteralPath 'X:\raw-esp.txt' -Value $DiskPart -Encoding Ascii
            Run 'diskpart.exe' @('/s', 'X:\raw-esp.txt')
        }
        $MountedEsp = Get-Partition -DriveLetter $EspDrive
        if ($MountedEsp.DiskNumber -ne $Disk.Number -or $MountedEsp.PartitionNumber -ne $Esp[0].PartitionNumber) {
            throw 'The captured EFI partition did not mount on the draft'
        }
        if ($WindowsRoot -match '^[A-WYZ]:\\$') {
            $WindowsDrive = $WindowsRoot.Substring(0, 1)
            $MountedWindows = Get-Partition -DriveLetter $WindowsDrive
            if ($MountedWindows.DiskNumber -ne $Disk.Number -or $MountedWindows.PartitionNumber -ne $WindowsPartitionNumber) {
                throw 'The captured Windows drive letter no longer belongs to the draft'
            }
            $VolumeKey = "\DosDevices\${WindowsDrive}:"
        } else {
            $VolumePaths = @(& 'mountvol.exe' $WindowsRoot '/L' | ForEach-Object { $_.Trim() } |
                Where-Object { $_ -match '^\x5c{2}\?\x5cVolume\{[0-9A-Fa-f-]+\}\x5c$' })
            if ($LASTEXITCODE -ne 0 -or $VolumePaths.Count -ne 1) {
                throw 'Could not identify the mounted Windows draft volume'
            }
            # MountedDevices also keeps a volume GUID entry when no drive letter exists.
            $VolumeKey = '\??\' + $VolumePaths[0].Substring(4).TrimEnd('\')
        }
        $DraftMapping = (Get-ItemProperty -LiteralPath 'HKLM:\SYSTEM\MountedDevices' -Name $VolumeKey).$VolumeKey
        if ($DraftMapping -isnot [byte[]] -or $DraftMapping.Length -eq 0) { throw 'WinPE did not record the captured draft volume identity' }
        Run 'reg.exe' @('load','HKLM\DM_RAW_SYSTEM',"${WindowsRoot}Windows\System32\config\SYSTEM")
        try {
            $Mappings = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('DM_RAW_SYSTEM\MountedDevices', $true)
            if (-not $Mappings) { throw 'Captured Windows has no mounted-device registry key' }
            try {
                if ($Mappings.GetValue('\DosDevices\C:') -isnot [byte[]]) {
                    throw 'Raw capture requires Windows installed as C:'
                }
                $Mappings.SetValue('\DosDevices\C:', $DraftMapping, [Microsoft.Win32.RegistryValueKind]::Binary)
            } finally { $Mappings.Dispose() }
        } finally { Run 'reg.exe' @('unload','HKLM\DM_RAW_SYSTEM') }
        Run 'bcdboot.exe' @("${WindowsRoot}Windows",'/s',"${EspDrive}:",'/f','UEFI','/c')
    }
    Report 'adapting' 78 'Arming the installed Windows volume for firmware iBFT boot and normal-boot verification'
    $NicInventory = @{ boot_nic_ids = $NicIds; boot_nic_mac = $NicMac }
    if ($BootDevices[0].PNPDeviceID -like 'PCI\*') {
        $NicInventory.boot_nic_instance_id = $BootDevices[0].PNPDeviceID
    }
    $Manifest = Invoke-RestMethod -Uri "$Base/adaptation" -Method Post -ContentType 'application/json' -Body ($NicInventory | ConvertTo-Json -Compress)
    # The server is the source of truth for the servicing helper so a WinPE image
    # with an older baked copy cannot silently service a clone with stale code.
    if ($Manifest.servicer_url) {
        try {
            Receive-WinPeFile $Manifest.servicer_url $Servicer 'the Windows servicer'
            if ((Get-Item $Servicer).Length -ne [Int64]$Manifest.servicer_bytes) { throw 'Windows servicer size does not match the manifest' }
            $Stream = [IO.File]::OpenRead($Servicer)
            try { $Actual = ([BitConverter]::ToString([Security.Cryptography.SHA256]::Create().ComputeHash($Stream))).Replace('-','').ToLower() } finally { $Stream.Dispose() }
            if ($Actual -ne $Manifest.servicer_sha256) { throw 'Windows servicer checksum does not match the manifest' }
        } catch {
            Remove-Item $Servicer -Force -ErrorAction SilentlyContinue
            throw
        }
    } elseif (-not (Test-Path $Servicer -PathType Leaf)) {
        throw 'WinPE shared Windows servicer is missing and the server did not advertise one'
    }
    Receive-DriverBundle $Manifest
    $AdaptResult = Invoke-OfflineAdaptation $Manifest.boot_arm $Manifest.reporter ($OperatorGui -or $CaptureWindows -or $RawCapture)
    if ($Manifest.servicer_gui_url) {
        # Installed Windows gets the desktop window beside the reporter.
        $DesktopGui = Join-Path $WindowsRoot 'Program Files\Diskless Manager\diskless-windows-servicer-gui.exe'
        try {
            Receive-WinPeFile $Manifest.servicer_gui_url $DesktopGui 'the Windows client window'
            if ((Get-FileHash -LiteralPath $DesktopGui -Algorithm SHA256).Hash -ne $Manifest.servicer_gui_sha256) { throw 'Windows client window checksum does not match the manifest' }
        } catch {
            Remove-Item -LiteralPath $DesktopGui -Force -ErrorAction SilentlyContinue
            throw
        }
    }
    if ($OperatorGui) {
        if ($AdaptResult.result.drivers_added -gt 0) {
            Report 'adapting' 79 'Installed catalog drivers and configured the image for iSCSI boot'
        } else {
            Report 'adapting' 79 'Configured existing NIC drivers in the image for iSCSI boot'
        }
    }
    $NicIdentityFallback = Install-BootNicIdentity ($WindowsRoot.TrimEnd('\')) $BootDevices[0].PNPDeviceID ([bool]$Manifest.preserve_boot_nic_identities)
    if (-not $NicIdentityFallback) {
        Report 'adapting' 80 "Installed the boot NIC network identity into the draft ($script:NicIdentityNote)"
    } else {
        Report 'adapting' 80 "Using hardware-ID boot binding. $NicIdentityFallback"
    }
    foreach ($Card in @($Manifest.saved_cards | Where-Object { $_ })) {
        try { Add-SavedNetworkCard $Card }
        catch { throw "The saved network card '$($Card.name)' was not added: $($_.Exception.Message)" }
    }
@@ANSWER_FILE_INSTALL@@
    Remove-Item 'X:\drivers' -Recurse -Force -ErrorAction SilentlyContinue
    foreach ($Mount in $TemporaryMounts) { Remove-PartitionAccessPath @Mount }
    $TemporaryMounts = @()
    if (-not $AdaptExisting) { $Disk | Set-Disk -IsOffline $true }
    Report 'installed' 88 'Installation and offline adaptation completed; waiting for server save and verification boot'
    if ($OperatorGui) {
        Restart-WinPe $true
    } else {
        Restart-WinPe $false
    }
} catch {
    foreach ($Mount in $TemporaryMounts) {
        try { Remove-PartitionAccessPath @Mount } catch { Write-Warning 'Could not remove temporary Windows mount' }
    }
    if ($Disk -and -not $AdaptExisting) {
        try { $Disk | Set-Disk -IsOffline $true } catch { Write-Warning 'Could not offline the private target disk' }
    }
    if ($ImagePath -and (Test-Path $ImagePath)) {
        try { Remove-Item $ImagePath -Force } catch { Write-Warning 'Could not remove the downloaded image from the private target' }
    }
    # Diagnostics deliberately avoid command arguments, CHAP credentials and token URLs.
    $Detail = $_.Exception.Message
    if ([string]::IsNullOrWhiteSpace($Detail)) { $Detail = 'unknown installer error' }
    $Detail = ($Detail -split "`r?`n")[0].TrimEnd('.')
    $Detail = $Detail -replace 'https?://\S+', '<url>'
    if ($ChapSecret) { $Detail = $Detail.Replace($ChapSecret, '<credential>') }
    if ($Detail.Length -gt 200) { $Detail = $Detail.Substring(0, 200) }
    $Failure = "Windows installation failed: $Detail. The private draft is retained for recovery; inspect the session event."
    try { Report 'failed' 10 $Failure } catch { Write-Warning 'Could not record installer failure' }
    if ($OperatorGui) { Write-Output "DISKLESS_GUI_STATUS $Failure" }
    Write-Error $Failure -ErrorAction Continue
    Write-Warning 'Windows installation stopped. Do not retry against a different disk; contact the administrator.'
    exit 1
} finally {
    if ($WinPeConsole -and -not $WinPeConsole.HasExited) {
        try { Stop-Process -InputObject $WinPeConsole -Force -ErrorAction Stop }
        catch { Write-Warning 'Could not stop the WinPE console' }
    }
}
