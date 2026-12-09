# Once per PC, while it builds its base (kept at every later start): this PC's own TPM attestation key for Call of Duty.
# 1. The image carries the TPM maker's intermediate certificates of the PC it was made on (Windows keeps a copy in the
#    registry). With those, Microsoft's attestation service refuses this PC: HTTP 400 "No valid TPM EK/Platform
#    certificate". Forget the copy; Windows' own TPM maintenance task reads this PC's certificates from its TPM again.
# 2. Make the key the game's Secure Attestation Wizard makes: its enrollaik.exe runs exactly this certreq line.
# Never clears the TPM. Needs the internet (Microsoft's service). Exit code 0 = this PC has its key and certificate.
$ErrorActionPreference = 'Continue'
$E = 'HKLM:\SYSTEM\CurrentControlSet\Services\TPM\WMI\Endorsement'
function Thumbs($s) { (@(Get-ChildItem "$E\$s\Certificates" -ErrorAction SilentlyContinue) | ForEach-Object { $_.PSChildName.Substring(0, 8) }) -join ' ' }
function Forget($s) { foreach ($x in @(Get-ChildItem "$E\$s\Certificates" -ErrorAction SilentlyContinue)) { try { Remove-Item $x.PSPath -Recurse -Force -ErrorAction Stop } catch { "  could not remove $s\$($x.PSChildName.Substring(0,8)): $_" } } }
function Maintenance {
  $p = '\Microsoft\Windows\TPM\'; $n = 'Tpm-Maintenance'
  try { Start-ScheduledTask -TaskPath $p -TaskName $n -ErrorAction Stop } catch { "  $n not started: $_"; return }
  $t0 = Get-Date
  do { Start-Sleep 3; $st = (Get-ScheduledTask -TaskPath $p -TaskName $n).State } while ($st -eq 'Running' -and ((Get-Date) - $t0).TotalSeconds -lt 150)
  "  {0}: {1} after {2} s, result 0x{3:X}" -f $n, $st, [int]((Get-Date) - $t0).TotalSeconds, (Get-ScheduledTaskInfo -TaskPath $p -TaskName $n).LastTaskResult
}
function Enroll {
  # As the wizard does: an ActivisionAIK key already in this TPM (the PC the image was made on) is removed first,
  # or certreq answers "Object already exists". No such key: certutil says so, nothing happens.
  & certutil.exe -csp tpm -delkey ActivisionAIK 2>&1 | Out-Null
  $o = (& certreq.exe -enrollaik -f -q -machine -config '""' ActivisionAIK 2>&1 | Out-String)
  $script:code = $LASTEXITCODE
  "  certreq -enrollaik ActivisionAIK: exit 0x{0:X8}" -f $script:code
  ($o -split "`r?`n") | Where-Object { $_ -match 'Message|HTTP/|Disposition|Request Processor|rror' } | Select-Object -First 5 | ForEach-Object { '    ' + $_.Trim() }
}
"host $env:COMPUTERNAME  $(Get-Date -Format s)"
$before = Thumbs 'IntermediateCACertStore'
Forget 'IntermediateCACertStore'
Maintenance
$after = Thumbs 'IntermediateCACertStore'
"  TPM maker's intermediate certificates: from the image [$before], this PC's [$after]" + $(if ($before -and $before -eq $after) { '  (unchanged)' } else { '' })
$script:code = 1
foreach ($try in 1..4) {
  Enroll
  if ($script:code -eq 0) { break }
  if ($try -eq 2) {
    '  still refused: forgetting the remembered endorsement certificates and key as well'
    Forget 'IntermediateCACertStore'; Forget 'EKCertStore'; Forget 'EKCertStoreECC'
    foreach ($v in 'EkPub', 'EkTries', 'EkNoFetch', 'EkRetryLast') { Remove-ItemProperty -Path $E -Name $v -Force -ErrorAction SilentlyContinue }
  }
  Start-Sleep 10
  Maintenance
}
$d = "$env:ProgramData\Microsoft\Crypto\PCPKSP"
Get-ChildItem $d -Recurse -File -Force -ErrorAction SilentlyContinue | Where-Object { $_.LastWriteTime -gt (Get-Date).AddMinutes(-15) -and $_.FullName -notlike '*WindowsEK*' } | ForEach-Object {
  $by = [IO.File]::ReadAllBytes($_.FullName); $m = [regex]::Match([Text.Encoding]::Unicode.GetString($by, 0, [Math]::Min(400, $by.Length)), '[A-Za-z0-9 _\-\.]{6,}')
  "  key [{0}] {1} bytes ({2})" -f $m.Value, $_.Length, $(if ($_.Length -gt 2600 -or ($m.Value -like '*ECC*' -and $_.Length -gt 2000)) { 'with its certificate' } else { 'no certificate yet' })
}
if ($script:code -eq 0) { 'RESULT: this PC has its ActivisionAIK key and certificate' } else { 'RESULT: FAILED - no certificate for ActivisionAIK on this PC' }
exit $script:code
