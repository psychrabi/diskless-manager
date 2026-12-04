# Runs only in the dedicated WinPE installer image. Never execute on the server.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$Base = '@@URL@@'
$ExpectedIqn = '@@IQN@@'
$ExpectedBytes = [UInt64]'@@BYTES@@'
$AdaptExisting = @@ADAPT_EXISTING@@
$Portal = '@@PORTAL@@'
$InitiatorIqn = '@@INITIATOR@@'
$ChapUser = '@@CHAP_USER@@'
$ChapSecret = '@@CHAP_SECRET@@'
$Disk = $null
$ImagePath = $null
$TemporaryMounts = @()
function Report([string]$State, [int]$Progress, [string]$Message) {
    Invoke-RestMethod -Uri "$Base/report" -Method Post -ContentType 'application/json' -Body (@{state=$State;progress=$Progress;message=$Message} | ConvertTo-Json -Compress) | Out-Null
}
function Run([string]$File, [string[]]$Arguments, [string]$Operation = $File) {
    & $File @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Operation failed with exit code $LASTEXITCODE" }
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
function Start-WinPeService([string]$Name) {
    # Start-Service reports only a generic failure, and this WinPE image has no
    # sc.exe, so drive the service through WMI and report its numeric result.
    $Filter = "Name='$Name'"
    $Service = Get-CimInstance Win32_Service -Filter $Filter
    if (-not $Service) { throw "The $Name service is missing from this WinPE image" }
    if ($Service.State -eq 'Running') { return }
    $Result = Invoke-CimMethod -InputObject $Service -MethodName StartService
    $Code = [int]$Result.ReturnValue
    $Deadline = (Get-Date).AddSeconds(60)
    $Now = $Service
    do {
        Start-Sleep -Seconds 2
        $Now = Get-CimInstance Win32_Service -Filter $Filter
    } while ($Now.State -notin @('Running', 'Stopped') -and (Get-Date) -lt $Deadline)
    if ($Code -ne 0 -or $Now.State -ne 'Running') {
        $Events = @(Get-WinEvent -FilterHashtable @{ LogName = 'System'; StartTime = (Get-Date).AddMinutes(-1) } -ErrorAction SilentlyContinue |
            Where-Object { $_.Message -match 'iSCSI' } | Select-Object -First 1 |
            ForEach-Object { "$($_.Id): $($_.Message -replace '\s+', ' ')" })
        throw "The $Name service did not start: result $Code, state $($Now.State), exit $($Now.ExitCode). $($Events -join ' ')"
    }
}
function Enable-IscsiInitiator {
    # Windows 11 WinPE disables the event log, and the iSCSI initiator service
    # cannot start without it. The supported workaround is to clear the WinPE
    # marker, start the log and the initiator, then restore the marker so
    # WinPE-only tools (wpeutil) keep working for the rest of the session.
    $MiniNT = 'HKLM:\SYSTEM\CurrentControlSet\Control\MiniNT'
    $script:WinPeMarker = Test-Path $MiniNT
    Stop-Service -Name eventlog -Force -ErrorAction SilentlyContinue
    Set-Service -Name eventlog -StartupType Manual -ErrorAction SilentlyContinue
    Set-Service -Name 'MSiSCSI' -StartupType Manual -ErrorAction SilentlyContinue
    if ($script:WinPeMarker) { Remove-Item -Path $MiniNT -Force }
    Start-WinPeService 'eventlog'
    Start-WinPeService 'MSiSCSI'
    # The initiator runs asynchronously, so a service that reports running and
    # then quits points at a missing WinPE dependency rather than a slow start.
    $Deadline = (Get-Date).AddSeconds(15)
    do {
        Start-Sleep -Seconds 3
        $Now = Get-CimInstance Win32_Service -Filter "Name='MSiSCSI'"
    } while ($Now.State -eq 'Running' -and (Get-Date) -lt $Deadline)
    if ($Now.State -ne 'Running') {
        $Events = @(Get-WinEvent -FilterHashtable @{ LogName = 'System'; StartTime = (Get-Date).AddMinutes(-1) } -ErrorAction SilentlyContinue |
            Where-Object { $_.Message -match 'iSCSI' } | Select-Object -First 1 |
            ForEach-Object { "$($_.Id): $($_.Message -replace '\s+', ' ')" })
        throw "The MSiSCSI service stopped after start: state $($Now.State), exit $($Now.ExitCode). $($Events -join ' ')"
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
    # The initiator's node name lives in its service parameters, and the
    # WinPE default would fall back to a read-only dynamic ACL instead of the
    # target's named ACL. Set it before the demand-start service reads it;
    # the iscsidsc node-name call is not available from WinPE.
    $IscsiService = 'HKLM:\SYSTEM\CurrentControlSet\Services\MSiSCSI'
    if (-not (Test-Path $IscsiService)) {
        throw 'Dedicated WinPE lacks the iSCSI Initiator service (WinPE-iSCSI optional component)'
    }
    New-Item -Path "$IscsiService\Parameters" -Force | Out-Null
    Set-ItemProperty -Path "$IscsiService\Parameters" -Name InitiatorName -Value $InitiatorIqn
    if ((Get-Service -Name 'MSiSCSI' -ErrorAction SilentlyContinue).Status -ne 'Running') {
        Enable-IscsiInitiator
    }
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
function Install-BootNicIdentity([string]$WindowsRoot, [string]$InstanceId) {
    if ($InstanceId -notmatch '^PCI\\[A-Z0-9_&.-]+\\[A-Z0-9_&.-]+$') { return 'The WinPE adapter has no usable PCI instance ID' }
    $ClassGuid = '{4d36e972-e325-11ce-bfc1-08002be10318}'
    $Source = 'SYSTEM\CurrentControlSet'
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
    $NicGuid = $Guid.ToString('B').ToUpperInvariant()
    $Interface = "Control\NetworkSetup2\Interfaces\$NicGuid"
    $Connection = "Control\Network\$ClassGuid\$NicGuid"
    if (-not (Test-Path "Registry::HKEY_LOCAL_MACHINE\$Source\$Interface\Kernel") -or
        -not (Test-Path "Registry::HKEY_LOCAL_MACHINE\$Source\$Interface\Properties") -or
        -not (Test-Path "Registry::HKEY_LOCAL_MACHINE\$Source\$Connection\Connection")) { return 'The WinPE network interface registry state is incomplete' }
    # WinPE and the offline image can publish the same package under different OEM INF names.
    $SourceInf = Join-Path "$env:SystemRoot\INF" $Driver.InfPath
    $Hash = (Get-FileHash -LiteralPath $SourceInf).Hash
    $Candidates = @(Get-ChildItem -LiteralPath "$WindowsRoot\Windows\INF" -Filter 'oem*.inf' -File)
    if ($Driver.InfPath -notmatch '^oem[0-9]+\.inf$') {
        $Candidates = @(Get-Item -LiteralPath "$WindowsRoot\Windows\INF\$($Driver.InfPath)" -ErrorAction SilentlyContinue)
    }
    $MatchingInfs = @($Candidates | Where-Object { (Get-FileHash -LiteralPath $_.FullName).Hash -eq $Hash })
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
        if ((Test-Path "Registry::HKEY_LOCAL_MACHINE\$Target\$Device") -or
            (Test-Path "Registry::HKEY_LOCAL_MACHINE\$Target\$Interface") -or
            (Test-Path "Registry::HKEY_LOCAL_MACHINE\$Target\$Connection")) { return 'The offline image already contains the WinPE device or interface identity' }
        # Preserve the source GUID and LUID together with Windows' binary network properties.
        $ClassPath = "Registry::HKEY_LOCAL_MACHINE\$Target\$TargetClass"
        $Slots = @(Get-ChildItem $ClassPath | ForEach-Object {
            try { $_.PSChildName } finally { $_.Close() }
        } | Where-Object { $_ -match '^[0-9]{4}$' })
        $UsedIndices = @($Slots | ForEach-Object {
            (Get-ItemProperty "$ClassPath\$_").NetLuidIndex
        })
        $InterfacesPath = "Registry::HKEY_LOCAL_MACHINE\$Target\Control\NetworkSetup2\Interfaces"
        $UsedIndices += @(Get-ChildItem $InterfacesPath | ForEach-Object {
            try {
                (Get-ItemProperty "$InterfacesPath\$($_.PSChildName)\Kernel" -ErrorAction SilentlyContinue).NetLuidIndex
            } finally { $_.Close() }
        })
        $NetLuidIndex = [int]$Driver.NetLuidIndex
        $LuidProperty = $null
        if ($UsedIndices -contains $NetLuidIndex) {
            $Kernel = Get-ItemProperty "Registry::HKEY_LOCAL_MACHINE\$Source\$Interface\Kernel"
            $Allocator = "Registry::HKEY_LOCAL_MACHINE\$Target\Services\NDIS\IfTypes\6"
            if ($Kernel.IfType -ne 6 -or $Kernel.NetLuidIndex -ne $NetLuidIndex -or
                $NetLuidIndex -gt 0xffffff -or (Test-Path $Allocator)) {
                return 'The colliding WinPE interface does not have a supported Ethernet LUID layout'
            }

            # This NetworkSetup2 property stores the packed LUID as DEVPROP_TYPE_UINT64.
            $LuidProperty = "$Interface\Properties\{a111f1f4-5923-47c0-9a68-d0bafb577901}\0004"
            $ExportPath = 'X:\diskless-nic-luid-export.reg'
            try {
                Run 'reg.exe' @('export', "HKLM\$Source\$LuidProperty", $ExportPath, '/y') 'Read WinPE network LUID property' | Out-Null
                $Encoded = Get-Content -LiteralPath $ExportPath | Where-Object { $_ -match '^@=hex\(ffff0009\):([0-9a-f]{2},){7}[0-9a-f]{2}$' }
            } finally {
                if (Test-Path -LiteralPath $ExportPath) { Remove-Item -LiteralPath $ExportPath }
            }
            if (@($Encoded).Count -ne 1) { return 'The WinPE Ethernet interface has an unsupported LUID property' }
            $Bytes = [byte[]](($Encoded -split ':', 2)[1].Split(',') | ForEach-Object { [Convert]::ToByte($_, 16) })
            $PackedLuid = [BitConverter]::ToUInt64($Bytes, 0)
            $PropertyIndex = [int](($PackedLuid -shr 24) -band 0xffffff)
            $Offset = $NetLuidIndex - $PropertyIndex
            if (($PackedLuid -shr 48) -ne 6 -or ($PackedLuid -band 0xffffff) -ne 0 -or $Offset -notin 0, 1) {
                return 'The WinPE Ethernet interface has inconsistent LUID values'
            }
            # Existing interface properties can also refer to the index immediately below their class index.
            $ReservedIndices = $UsedIndices + @($UsedIndices | ForEach-Object { [int]$_ - 1 })
            do { $NetLuidIndex++ } while ($NetLuidIndex -le 0xffffff -and
                ($ReservedIndices -contains $NetLuidIndex -or $ReservedIndices -contains ($NetLuidIndex - $Offset)))
            if ($NetLuidIndex -gt 0xffffff) { return 'The offline image has no free Ethernet LUID index' }
            $PackedLuid = ([uint64]6 -shl 48) -bor ([uint64]($NetLuidIndex - $Offset) -shl 24)
            $LuidBytes = ([BitConverter]::GetBytes($PackedLuid) | ForEach-Object { $_.ToString('x2') }) -join ','
        }
        $Slot = 0
        while ($Slots -contains ('{0:d4}' -f $Slot)) { $Slot++ }
        if ($Slot -gt 9999) { return 'The offline network class has no free adapter slot' }
        $TargetDriver = '{0}\{1:d4}' -f $ClassGuid, $Slot
        $Copies = @(@($Class, "Control\Class\$TargetDriver"), @($Device, $Device), @($Interface, $Interface), @($Connection, $Connection))
        for ($Index = 0; $Index -lt $Copies.Count; $Index++) {
            $Copy = $Copies[$Index]
            Run 'reg.exe' @('copy', "HKLM\$Source\$($Copy[0])", "HKLM\$Target\$($Copy[1])", '/s', '/f') "Copy boot NIC registry subtree $($Index + 1)" | Out-Null
        }
        Set-ItemProperty "Registry::HKEY_LOCAL_MACHINE\$Target\Control\Class\$TargetDriver" InfPath $MatchingInfs[0].Name
        Set-ItemProperty "Registry::HKEY_LOCAL_MACHINE\$Target\$Device" Driver $TargetDriver
        if ($LuidProperty) {
            Set-ItemProperty "Registry::HKEY_LOCAL_MACHINE\$Target\Control\Class\$TargetDriver" NetLuidIndex $NetLuidIndex
            Set-ItemProperty "Registry::HKEY_LOCAL_MACHINE\$Target\$Interface\Kernel" NetLuidIndex $NetLuidIndex
            $ImportPath = 'X:\diskless-nic-luid-import.reg'
            try {
                @('Windows Registry Editor Version 5.00', '', "[HKEY_LOCAL_MACHINE\$Target\$LuidProperty]", "@=hex(ffff0009):$LuidBytes", '') |
                    Set-Content -LiteralPath $ImportPath -Encoding Unicode
                Run 'reg.exe' @('import', $ImportPath) 'Write offline network LUID property' | Out-Null
            } finally {
                if (Test-Path -LiteralPath $ImportPath) { Remove-Item -LiteralPath $ImportPath }
            }
        }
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
    $Candidates
}
try {
    if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64') { throw 'Windows unattended installation requires amd64 WinPE' }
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
    $InitiatorAddresses = @($BootConnections | Select-Object -ExpandProperty InitiatorAddress -Unique)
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
    $BootDevices = @(Get-CimInstance Win32_PnPEntity -Filter "ClassGuid='{4d36e972-e325-11ce-bfc1-08002be10318}'" | Where-Object { $_.PNPDeviceID -eq $BootAdapters[0].PNPDeviceID })
    if ($BootDevices.Count -ne 1) { throw 'The iSCSI boot adapter has no unique network PnP device' }
    $NicIds = @(@($BootDevices[0].HardwareID) + @($BootDevices[0].CompatibleID) | Where-Object { $_ } | Select-Object -Unique)
    if (-not $NicIds) { throw 'The iSCSI boot adapter has no PnP hardware or compatible IDs' }
    $NicMac = $BootAdapters[0].MACAddress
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
    if ($AdaptExisting) {
        # Windows can mark the populated session LUN critical and reject even no-op state changes.
        if ($Disk.IsOffline) { $Disk | Set-Disk -IsOffline $false }
        if ((Get-Disk -Number $Disk.Number).IsReadOnly) { $Disk | Set-Disk -IsReadOnly $false }
        $Candidates = @()
        # Enumerate partitions only through the exact session-owned clone disk.
        foreach ($Partition in @(Get-Partition -DiskNumber $Disk.Number)) {
            $Root = $null
            if ($Partition.DriveLetter) {
                $Root = "$($Partition.DriveLetter):\"
            } elseif ($Partition.Type -ne 'Reserved' -and $Partition.Type -ne 'System') {
                $Root = "X:\adapt-mount-$($Partition.PartitionNumber)\"
                New-Item -ItemType Directory -Path $Root -Force | Out-Null
                $Mount = @{ DiskNumber = $Disk.Number; PartitionNumber = $Partition.PartitionNumber; AccessPath = $Root }
                # Record before mounting so partial mount failures are cleaned up too.
                $TemporaryMounts += $Mount
                Add-PartitionAccessPath @Mount
            }
            if ($Root -and (Test-Path "${Root}Windows\System32\config\SYSTEM" -PathType Leaf) -and (Test-Path "${Root}Windows\System32\ntoskrnl.exe" -PathType Leaf)) {
                $Candidates += $Root
            }
        }
        if ($Candidates.Count -ne 1) { throw 'Expected exactly one existing Windows partition on the private clone' }
        $WindowsRoot = $Candidates[0]
    } else {
    # Confirm the image is served before the first destructive instruction. The
    # image itself cannot be staged on X: because WinPE's RAM disk is sized from
    # boot.wim and has far less free space than a Windows image, so it is
    # downloaded to the new Windows volume that was just sized for it.
    try { $Available = Invoke-WebRequest -UseBasicParsing -Method Head -Uri "$Base/install.wim" }
    catch { throw "install.wim is unavailable, refusing to repartition the target: $($_.Exception.Message)" }
    if ($Available.StatusCode -ne 200) { throw "install.wim is unavailable, refusing to repartition the target ($($Available.StatusCode))" }
    $Again = @(Get-TargetDisks $Sessions[0] | Where-Object { $_.Number -eq $Disk.Number -and $_.BusType -eq 'iSCSI' -and $_.Size -eq $ExpectedBytes })
    if ($Again.Count -ne 1 -or $Again[0].IsBoot -or $Again[0].IsSystem) { throw 'Target identity changed before partition' }
    $Disk | Set-Disk -IsOffline $false
    $Disk | Set-Disk -IsReadOnly $false
    # A freshly provisioned draft arrives without a partition table, and
    # Clear-Disk fails on an uninitialized disk.
    if ((Get-Disk -Number $Disk.Number).PartitionStyle -ne 'RAW') {
        $Disk | Clear-Disk -RemoveData -RemoveOEM -Confirm:$false
    }
    $Disk | Initialize-Disk -PartitionStyle GPT
    $Esp = New-Partition -DiskNumber $Disk.Number -Size 260MB -GptType '{c12a7328-f81f-11d2-ba4b-00a0c93ec93b}' -AssignDriveLetter
    $Esp | Format-Volume -FileSystem FAT32 -Confirm:$false | Out-Null
    New-Partition -DiskNumber $Disk.Number -Size 16MB -GptType '{e3c9e316-0b5c-4db8-817d-f92df00215ae}' | Out-Null
    $Windows = New-Partition -DiskNumber $Disk.Number -UseMaximumSize -AssignDriveLetter
    $Windows | Format-Volume -FileSystem NTFS -Confirm:$false | Out-Null
    Report 'installing' 35 'Assigned target partitioned; downloading and applying Windows image index 1'
    $WindowsRoot = "$($Windows.DriveLetter):\"
    $ImagePath = Join-Path $WindowsRoot 'install.wim'
    $Scratch = Join-Path $WindowsRoot 'dism-scratch'
    New-Item -ItemType Directory -Path $Scratch -Force | Out-Null
    # WebClient streams straight to disk; Invoke-WebRequest buffers the whole image in memory.
    $Client = New-Object System.Net.WebClient
    try { $Client.DownloadFile("$Base/install.wim", $ImagePath) } finally { $Client.Dispose() }
    Run 'dism.exe' @('/Apply-Image',"/ImageFile:$ImagePath",'/Index:1',"/ApplyDir:$WindowsRoot","/ScratchDir:$Scratch")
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
    } finally { [GC]::Collect(); Run 'reg.exe' @('unload','HKLM\DM_INSTALL_SYSTEM') }
    Run 'bcdboot.exe' @("${WindowsRoot}Windows",'/s',"$($Esp.DriveLetter):",'/f','UEFI')
    }
    Report 'adapting' 78 'Arming the installed Windows volume for firmware iBFT boot and normal-boot verification'
    $Manifest = Invoke-RestMethod -Uri "$Base/adaptation" -Method Post -ContentType 'application/json' -Body (@{ boot_nic_ids = $NicIds; boot_nic_mac = $NicMac } | ConvertTo-Json -Compress)
    # The server is the source of truth for the servicing helper so a WinPE image
    # with an older baked copy cannot silently service a clone with stale code.
    if ($Manifest.servicer_url) {
        try {
            Invoke-WebRequest -UseBasicParsing -Uri $Manifest.servicer_url -OutFile $Servicer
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
    if ($Manifest.driver_bundle_url) {
        Invoke-WebRequest -UseBasicParsing -Uri $Manifest.driver_bundle_url -OutFile 'X:\drivers.zip'
        if ((Get-Item 'X:\drivers.zip').Length -ne [Int64]$Manifest.driver_bundle_bytes) { throw 'Driver bundle size does not match the manifest' }
        $Stream = [IO.File]::OpenRead('X:\drivers.zip')
        try { $Actual = ([BitConverter]::ToString([Security.Cryptography.SHA256]::Create().ComputeHash($Stream))).Replace('-','').ToLower() } finally { $Stream.Dispose() }
        if ($Actual -ne $Manifest.driver_bundle_sha256) { throw 'Driver bundle checksum does not match the manifest' }
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        Remove-Item 'X:\drivers' -Recurse -Force
        [IO.Compression.ZipFile]::ExtractToDirectory('X:\drivers.zip', 'X:\drivers')
        Remove-Item 'X:\drivers.zip' -Force
    }
    $AdaptRequest = @{
        image_path = $WindowsRoot.TrimEnd('\')
        driver_root = 'X:\drivers'
        commit = $true
        boot_arm = $Manifest.boot_arm
        reporter = $Manifest.reporter
    } | ConvertTo-Json -Depth 8 -Compress
    $AdaptRequest | & $Servicer adapt-volume | Set-Content -Path 'X:\adapt-result.json' -Encoding ASCII
    if ($LASTEXITCODE -ne 0) { throw 'Shared Windows adaptation failed' }
    $AdaptResult = Get-Content -Raw 'X:\adapt-result.json' | ConvertFrom-Json
    if ($AdaptResult.ok -ne $true) { throw 'Shared Windows adaptation did not commit' }
    $NicIdentityFallback = Install-BootNicIdentity ($WindowsRoot.TrimEnd('\')) $BootDevices[0].PNPDeviceID
    if (-not $NicIdentityFallback) {
        Report 'adapting' 80 'Installed the WinPE boot NIC device and network interface state into the draft'
    } else {
        Report 'adapting' 80 "Using hardware-ID boot binding. $NicIdentityFallback"
    }
    Remove-Item 'X:\drivers' -Recurse -Force -ErrorAction SilentlyContinue
    foreach ($Mount in $TemporaryMounts) { Remove-PartitionAccessPath @Mount }
    $TemporaryMounts = @()
    if (-not $AdaptExisting) { $Disk | Set-Disk -IsOffline $true }
    Report 'installed' 88 'Installation and offline adaptation completed; waiting for server save and verification boot'
    # The WinPE marker only had to stay cleared while the initiator started.
    if ($script:WinPeMarker) { New-Item -Path 'HKLM:\SYSTEM\CurrentControlSet\Control\MiniNT' -Force | Out-Null }
    wpeutil shutdown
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
    $Detail = ($Detail -split "`r?`n")[0]
    $Detail = $Detail -replace 'https?://\S+', '<url>'
    if ($Detail.Length -gt 400) { $Detail = $Detail.Substring(0, 400) }
    $Failure = "Windows installation failed: $Detail. The private draft is retained for recovery; inspect the session event."
    try { Report 'failed' 10 $Failure } catch { Write-Warning 'Could not record installer failure' }
    Write-Error $Failure -ErrorAction Continue
    Write-Warning 'Windows installation stopped. Do not retry against a different disk; contact the administrator.'
    exit 1
}
