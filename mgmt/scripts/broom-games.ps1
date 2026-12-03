# Games disks (Images page) as drive letters: the server says which ones this machine gets (its group), one line each
# "<name> <iqn> <letter> <mode>": mode 1 = this machine is that disk's update machine, 0 = a machine with an SSD,
# 2 = a diskless machine: the iqn is its own copy of the disk on the server (writable, its writes dropped at its next
# PXE boot), whose games.vhdx it attaches directly (no SSD for a differencing disk). Diskless machines run this from
# broom-watch.ps1 -Dir. Each comes over iSCSI READ-ONLY and holds
# games.vhdx; this machine opens it through a differencing VHDX on its SSD (BROOMWIN broom\games-<name>-child.vhdx,
# deleted by the stage every boot), so a guest's writes stay on this machine until the next boot and the games disk
# never changes. A disk's update machine gets it writable and attaches games.vhdx itself: the server keeps those
# writes apart until the admin saves them. Run by broom-bootorder.ps1 (SYSTEM, at startup + every 5 minutes): does
# what is missing, nothing once every drive is there. Errors -> %SystemRoot%\Temp\broom-games.log. ASCII only.
# -LinesFile: the lines come from that file instead (the maintenance VM on the server, broom-diskless.ps1): there the
# disks are local disks of the VM, named "serial:<disk serial>", always in update mode. A golden's maintenance PC
# runs this too (broom-diskless.ps1, and the golden's BroomGames task): the server lists it only the disks it is the
# update machine of.
# Why mode 2 (diskless): such a machine has no SSD to hold a differencing VHDX, so its writes (game settings, saves,
# shader caches) go to its own layer on the server instead, and that layer is dropped at its next PXE boot - the same
# clean-every-boot rule as the SSD machines, one sparse copy per machine rather than a full copy of the disk.
# A diskless machine also runs this BEFORE LOGON (task BroomGames, started and waited for by a machine startup script,
# both set up in its base by broom-diskless.ps1): its games drives are there when the desktop and whatever starts with
# it (game launchers) come up. -WaitS: how long that run waits for the server before it lets the logon go on (the
# agent's run comes later).
param([string]$Srv, [string]$LinesFile, [int]$WaitS = 90, [string]$DefenderSkip = '')
$ErrorActionPreference = 'Stop'
# One run at a time: the run before logon and the agent's would attach the same disk side by side (seen: "The
# requested access path is already in use"). The second waits, then finds every drive up and has nothing to do.
$one = New-Object Threading.Mutex($false, 'Global\BroomGames')
try { [void]$one.WaitOne(180000) } catch [Threading.AbandonedMutexException] { }
function Done { try { $one.ReleaseMutex() } catch { }; exit }
# The run at startup comes before the network is up (DHCP): wait for the server up to ~90 s instead of giving up
# until the next run 5 minutes later.
$list = $null
if ($LinesFile) { $list = [IO.File]::ReadAllText($LinesFile) }
$until = (Get-Date).AddSeconds($WaitS)
while ($null -eq $list -and (Get-Date) -lt $until) {
  try {
    $r = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 -Uri "http://$Srv/api/games/for"
    $list = $r.Content
    # With the list: what the Diskless page chose for Defender and the games drives (see Defender below).
    $r.Headers.GetEnumerator() | Where-Object { $_.Key -ieq 'X-Broom-Defender-Skip' } | ForEach-Object { $DefenderSkip = [string]$_.Value }
  } catch { Start-Sleep 3 }
}
if ($null -eq $list) { Done }

$log = "$env:SystemRoot\Temp\broom-games.log"
function Log($m) { Add-Content -Encoding ascii $log ((Get-Date -Format s) + ' ' + $m) }
function DP([string[]]$lines) {
  $f = "$env:SystemRoot\Temp\broom-diskpart.txt"
  Set-Content -Encoding ascii $f $lines
  $o = & diskpart /s $f | Out-String
  if ($LASTEXITCODE -ne 0) { throw "diskpart: $o" }
}
# A volume mounted on a folder of C: (no drive letter for the guest to see; C: is reset every boot: done again).
# A golden may hold this very folder as a mount of this volume (kept from a session that updated games on the golden's
# maintenance machine): Windows then puts the volume back on it by itself the moment the disk shows up, and adding
# the path at that instant fails with "The requested access path is already in use" (seen: the run before the logon
# gave up, the drive came 8 s later from the agent's run). So a refusal is followed by a look: mounted there -> fine.
function MountAt($part, $dir) {
  if (-not (Test-Path $dir)) { New-Item -ItemType Directory -Force $dir | Out-Null }
  if ($part.AccessPaths -contains "$dir\") { return }
  try { $part | Add-PartitionAccessPath -AccessPath $dir }
  catch {
    for ($i = 0; $i -lt 10; $i++) {
      if ((Get-Partition -DiskNumber $part.DiskNumber -PartitionNumber $part.PartitionNumber).AccessPaths -contains "$dir\") { return }
      Start-Sleep -Milliseconds 500
    }
    throw
  }
}
# The games disk's own partition (it only holds games.vhdx) is reached through its folder: no drive letter for the
# guest to see. Windows gives a new / newly online partition one by itself -> removed (works on the read-only disk:
# letters live in Windows, not on the disk). $flag (the update machine, disk writable): the GPT "no default drive
# letter" attribute too, kept on the disk, so no machine gives it one any more.
function Hide($p, $flag) {
  if ($flag -and -not $p.NoDefaultDriveLetter) { Set-Partition -DiskNumber $p.DiskNumber -PartitionNumber $p.PartitionNumber -NoDefaultDriveLetter $true }
  if ($p.DriveLetter -match '[A-Z]') { Remove-PartitionAccessPath -DiskNumber $p.DiskNumber -PartitionNumber $p.PartitionNumber -AccessPath "$($p.DriveLetter):\" }
}
function BasicPart($n) { Get-Partition -DiskNumber $n -ErrorAction SilentlyContinue | Where-Object Type -eq 'Basic' | Select-Object -First 1 }
# Grow a partition to all the space after it (the disk under it grew).
function Grow($p) {
  $max = (Get-PartitionSupportedSize -DiskNumber $p.DiskNumber -PartitionNumber $p.PartitionNumber).SizeMax
  if ($max -gt $p.Size + 1GB) { Resize-Partition -DiskNumber $p.DiskNumber -PartitionNumber $p.PartitionNumber -Size $max }
  Get-Partition -DiskNumber $p.DiskNumber -PartitionNumber $p.PartitionNumber
}
function NewNtfs($n, $label) {
  Initialize-Disk -Number $n -PartitionStyle GPT
  $p = New-Partition -DiskNumber $n -UseMaximumSize
  Format-Volume -Partition $p -FileSystem NTFS -NewFileSystemLabel $label -Confirm:$false | Out-Null
}
# The VHDX `$file` is attached and holds drive `$L` = this disk is up.
function Ready($file, $L) {
  $i = Get-DiskImage -ImagePath $file -ErrorAction SilentlyContinue
  $i -and $i.Attached -and ((($i | Get-Disk | Get-Partition).DriveLetter) -contains [char]$L)
}
function SetLetter($vd, $L) {
  if ($vd.IsOffline) { Set-Disk -Number $vd.Number -IsOffline $false }
  $q = BasicPart $vd.Number
  if ($q.DriveLetter -ne [char]$L) { Set-Partition -DiskNumber $vd.Number -PartitionNumber $q.PartitionNumber -NewDriveLetter $L }
}
# A VHDX attached, its disk returned. Attached with Mount-DiskImage -NoDriveLetter: diskpart's "attach vdisk" lets
# Windows give the volume the first free letter until SetLetter moves it (seen on diskless machines: D: for 7 to 10
# seconds, then G: - a launcher started in between finds its library on the wrong drive, then loses it), and diskpart
# was seen failing before the logon ("DiskPart encountered an error starting the COM services"). Mount-DiskImage
# needs SeManageVolumePrivilege: a task run as SYSTEM has it, a Group Policy startup script's process does not. The
# disk's number comes a moment after Mount-DiskImage returns. diskpart stays as the fallback.
function Attach($file) {
  if (-not (Get-DiskImage -ImagePath $file).Attached) {
    try { Mount-DiskImage -ImagePath $file -NoDriveLetter -ErrorAction Stop | Out-Null }
    catch { Log "$file - Mount-DiskImage: $($_.Exception.Message) - attached with diskpart"; DP "select vdisk file=`"$file`"", 'attach vdisk' }
  }
  for ($i = 0; $i -lt 150; $i++) {
    $n = (Get-DiskImage -ImagePath $file).Number
    if ($null -ne $n) { $d = Get-Disk -Number $n -ErrorAction SilentlyContinue; if ($d) { return $d } }
    Start-Sleep -Milliseconds 200
  }
  throw "$file is attached but its disk did not show up"
}

function GamesDisk($name, $iqn, $L, $mode) {
  $upd = $mode -eq '1'; $own = $mode -eq '2'
  # The maintenance VM: a local disk found by its serial, update mode only. Its folder is outside ProgramData\broom
  # and is let go again once games.vhdx is attached (below): no mount point is ever saved into the golden.
  $local = $iqn -like 'serial:*'
  if ($local -and -not $upd) { throw 'a VM disk is always in update mode' }
  $store = if ($local) { "$env:SystemRoot\Temp\broom-vm-games\$name" } else { "$env:ProgramData\broom\games\$name" }
  $vhd = "$store\games.vhdx"
  $ssd = "$env:ProgramData\broom\ssd"
  $child = "$ssd\broom\games-$name-child.vhdx"
  if (Ready ($(if ($upd -or $own) { $vhd } else { $child })) $L) { return }

  $disk = $null
  if ($local) {
    # 1'. The VM's disk with that serial.
    $serial = $iqn.Substring(7)
    for ($i = 0; $i -lt 30 -and -not $disk; $i++) {
      $disk = Get-Disk | Where-Object { $_.SerialNumber -and $_.SerialNumber.Trim() -eq $serial } | Select-Object -First 1
      if (-not $disk) { Start-Sleep 1 }
    }
  } else {
  # 1. Its iSCSI session (not persistent: made again every boot).
  if (-not (Get-IscsiTargetPortal | Where-Object TargetPortalAddress -eq $Srv)) { New-IscsiTargetPortal -TargetPortalAddress $Srv | Out-Null }
  $sess = Get-IscsiSession | Where-Object { $_.TargetNodeAddress -eq $iqn -and $_.IsConnected }
  if (-not $sess) { $null = Connect-IscsiTarget -NodeAddress $iqn -TargetPortalAddress $Srv }
  for ($i = 0; $i -lt 30 -and -not $disk; $i++) {
    $sess = Get-IscsiSession | Where-Object { $_.TargetNodeAddress -eq $iqn -and $_.IsConnected }
    if ($sess) { $disk = Get-Disk -iSCSISession $sess -ErrorAction SilentlyContinue }
    if (-not $disk) { Start-Sleep 1 }
  }
  }
  if (-not $disk) { throw 'the disk did not show up' }
  if ($disk.IsOffline) { Set-Disk -Number $disk.Number -IsOffline $false }   # SAN policy: new shared disks offline
  if (($upd -or $own) -and $disk.IsReadOnly) { Set-Disk -Number $disk.Number -IsReadOnly $false }
  $disk = Get-Disk -Number $disk.Number

  if ($upd) {
    # 2a. Its update machine: the disk itself, writable. A new (empty) one is formatted and gets games.vhdx; a grown
    # one is grown at every layer (partition, games.vhdx, the partition inside).
    if ($disk.PartitionStyle -eq 'RAW') { Log "$name - new disk: formatting"; NewNtfs $disk.Number 'BROOMGAMES' }
    $p = Grow (BasicPart $disk.Number)
    MountAt $p $store
    Hide $p $true
    $mb =[math]::Floor($p.Size / 1MB) - 1024   # 1 GB left for NTFS + the VHDX's own metadata
    if (-not (Test-Path $vhd)) {
      DP "create vdisk file=`"$vhd`" maximum=$mb type=expandable"
    } elseif (-not (Get-DiskImage -ImagePath $vhd).Attached -and (Get-DiskImage -ImagePath $vhd).Size -lt ($mb - 1024) * 1MB) {
      Log "$name - games.vhdx grown to $mb MB"
      DP "select vdisk file=`"$vhd`"", "expand vdisk maximum=$mb"
    }
    $vd = Attach $vhd
    if ($vd.PartitionStyle -eq 'RAW') { NewNtfs $vd.Number $name.ToUpper() }
    $null = Grow (BasicPart $vd.Number)
    SetLetter $vd $L
    # games.vhdx stays attached (its file is open); the folder it was reached through goes. An update machine may
    # also be a golden's maintenance machine (one session for Windows and games) or the maintenance VM: what is on
    # its C: is saved into the golden, and a folder mount saved there comes back on every machine (see MountAt).
    try {
      Remove-PartitionAccessPath -DiskNumber $p.DiskNumber -PartitionNumber $p.PartitionNumber -AccessPath "$store\"
      Remove-Item -LiteralPath $store -Force -ErrorAction SilentlyContinue
    } catch { Log "$name - its folder $store stays: $($_.Exception.Message)" }
    Log "$name - UPDATE mode: writable as ${L}: - shut down properly when done, then Save on the server"
  } elseif ($own) {
    # 2c. A diskless machine: its own copy of the disk (the server keeps its writes until its next PXE boot), so
    # games.vhdx is attached as it is, writable - never formatted or grown here (that is the update machine's job).
    $p = BasicPart $disk.Number
    if (-not $p) { throw 'the disk is empty: set it up from its update machine first' }
    MountAt $p $store
    Hide $p $false
    if (-not (Test-Path $vhd)) { throw 'no games.vhdx on the disk yet: set it up from its update machine first' }
    SetLetter (Attach $vhd) $L
    Log "$name - diskless: its own copy as ${L}: (writes dropped at the next PXE boot)"
  } else {
    # 2b. Every other machine: games.vhdx read-only under this boot's differencing disk on the SSD (BROOMWIN: C: is
    # a VHDX itself, another VHDX cannot live in it).
    $p = BasicPart $disk.Number
    if (-not $p) { throw 'the disk is empty: set it up from its update machine first' }
    MountAt $p $store
    Hide $p $false
    if (-not (Test-Path $vhd)) { throw 'no games.vhdx on the disk yet: set it up from its update machine first' }
    MountAt (Get-Volume -FileSystemLabel BROOMWIN | Get-Partition) $ssd
    $ci = Get-DiskImage -ImagePath $child -ErrorAction SilentlyContinue
    if (-not ($ci -and $ci.Attached)) {
      if (Test-Path $child) { Remove-Item -Force $child }   # made over another version: never reused
      DP "create vdisk file=`"$child`" parent=`"$vhd`""
    }
    SetLetter (Attach $child) $L
  }
}

# Drive $L holds disk $name's volume (labelled with its name when made): a few ms, no storage cmdlet (their module
# alone takes ~0.75 s to load). Anything else (not there, another volume took the letter) -> the full check below.
function Up($name, $L) {
  try { $d = New-Object IO.DriveInfo "${L}:"; $d.IsReady -and $d.VolumeLabel -eq $name.ToUpper() } catch { $false }
}
$re = '^([a-z0-9-]+) (\S+) ([D-Z]) ([012])\s*$'
# Microsoft Defender and the games drives: "Defender does not scan the games drives" on the Diskless page. The server
# says what is wanted with its list (a header), the maintenance VM's caller with -DefenderSkip; neither -> nothing is
# touched. Wanted (1): an exclusion per games drive, there before the drive is (Add-MpPreference: it works with
# Tamper Protection on, where turning real-time protection off is refused without an error). Not wanted (0): the
# exclusions Broom added go, an admin's own stay - HKLM\SOFTWARE\Broom, DefenderSkips = the drives Broom excluded
# (kept beside the exclusions: both dropped with a machine's session, both saved with a golden). Seen on a lab
# machine: 1200 program files (565 MB) written to G: cost Defender 2.5 s of CPU, 0.2-0.3 s with the exclusion.
function Defender($want, [string[]]$letters) {
  if ($want -ne '1' -and $want -ne '0') { return }
  $key = 'HKEY_LOCAL_MACHINE\SOFTWARE\Broom'
  $mine = [string][Microsoft.Win32.Registry]::GetValue($key, 'DefenderSkips', '')
  # Nothing to do (the 5-minute runs, nearly always): no Defender cmdlet is loaded.
  $todo = if ($want -eq '1') { @($letters | Where-Object { $mine -notmatch $_ }) } else { @($mine.ToCharArray() | ForEach-Object { [string]$_ }) }
  if ($todo.Count -eq 0) { return }
  try {
    $have = @((Get-MpPreference -ErrorAction Stop).ExclusionPath)
    foreach ($L in $todo) {
      $p = "${L}:\"
      if ($want -eq '1') {
        # One an admin set by hand is not Broom's: left out of DefenderSkips, never removed here.
        if ($have -notcontains $p) { Add-MpPreference -ExclusionPath $p -ErrorAction Stop; $mine += $L; Log "Defender does not scan $p (Diskless page)" }
      } else {
        if ($have -contains $p) { Remove-MpPreference -ExclusionPath $p -ErrorAction Stop; Log "Defender scans $p again (Diskless page)" }
        $mine = $mine.Replace($L, '')
      }
    }
    [Microsoft.Win32.Registry]::SetValue($key, 'DefenderSkips', $mine)
  } catch { Log "Defender and the games drives: $($_.Exception.Message)" }
}
Defender $DefenderSkip @($list -split "`n" | Where-Object { $_ -match $re } | ForEach-Object { $Matches[3] })
# Every disk already up (the 5-minute runs, nearly always) -> nothing to do.
$lines = @($list -split "`n" | Where-Object { $_ -match $re -and -not (Up $Matches[1] $Matches[3]) })
if ($lines.Count -eq 0) { Done }
try {
  # The initiator service is manual by default.
  Set-Service MSiSCSI -StartupType Automatic
  Start-Service MSiSCSI
} catch { Log $_.Exception.Message; Done }
foreach ($l in $lines) {
  $null = $l -match $re
  $name = $Matches[1]
  try { GamesDisk $name $Matches[2] $Matches[3] $Matches[4] } catch { Log "$name - $($_.Exception.Message) (line $($_.InvocationInfo.ScriptLineNumber))" }
}
Done
