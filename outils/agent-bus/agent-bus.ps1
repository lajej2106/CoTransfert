# ============================================================================
#  CoTransfert - agent-bus : faire executer un prompt d'agent IA sur un autre
#  poste, a travers un dossier synchronise par CoTransfert.
#  Equivalent Windows PowerShell 5.1 de agent-bus.sh (meme format de message :
#  un poste Windows et un poste Linux/macOS se comprennent).
#
#    poste A :  agent-bus.ps1 ask "prompt"              depose un prompt signe
#    poste B :  agent-bus.ps1 run -Work DIR             execute, signe la reponse
#               agent-bus.ps1 keygen                    cree la cle (un poste)
#  Lancement :
#    powershell -ExecutionPolicy Bypass -File agent-bus.ps1 ask -Work C:\work\MonProjet "prompt"
#  Le bus est TOUJOURS <dossier du projet>\.agent-bus ; sans -Work, ask le
#  cherche en remontant depuis le dossier courant (comme .git).
#
#  Prompts ET reponses sont signes (HMAC-SHA256) avec une cle connue des deux
#  postes seulement : ni le hub ni le canal ne peuvent injecter un prompt ou
#  falsifier une reponse. La cle ne doit JAMAIS etre dans le dossier synchronise.
# ============================================================================
param(
    [Parameter(Position = 0)][string]$Command = "",
    [string]$Bus = "",              # n'existe plus : le bus est toujours <projet>\.agent-bus
    [string]$Work = "",
    [string]$Key = "",
    [string]$Resume = "",
    [Alias("c")][switch]$Continue,
    [string]$File = "",
    [switch]$NoWait,
    [switch]$Keep,
    [int]$Timeout = -1,             # ask : 0 = sans limite (defaut) ; run : 3600 par defaut
    [string]$Tools = "",
    [string]$PermissionMode = "acceptEdits",
    [string]$AgentCmd = "",
    [int]$MaxAge = 86400,
    [int]$Interval = 2,
    [switch]$Once,
    [switch]$Import,
    [switch]$Force,
    [Parameter(ValueFromRemainingArguments = $true)][string[]]$Prompt
)
$ErrorActionPreference = "Stop"
# Les appels [IO.File] resolvent les chemins relatifs depuis le dossier courant .NET.
[Environment]::CurrentDirectory = (Get-Location -PSProvider FileSystem).ProviderPath

$Version = "1"
$TmpExt = "abtmp"
$BusName = ".agent-bus"
$ConfDir = Join-Path $env:APPDATA "cotransfert-agent-bus"
$StateRoot = Join-Path $env:LOCALAPPDATA "cotransfert-agent-bus"
if (-not $Key) { $Key = Join-Path $ConfDir "key" }
if (-not $Tools) { $Tools = $env:AGENT_BUS_TOOLS }
if (-not $Tools) { $Tools = "Read,Grep,Glob,Edit,Write" }
$Utf8 = New-Object System.Text.UTF8Encoding($false)

function Log([string]$m) { [Console]::Error.WriteLine((Get-Date -Format "HH:mm:ss") + " " + $m) }
function Say([string]$m) { [Console]::Error.WriteLine($m) }
function Die([string]$m, [int]$code = 2) { Say ("agent-bus: " + $m); exit $code }

# --- Outils -------------------------------------------------------------------

function Test-Id([string]$s) { return ($s -match '^[A-Za-z0-9_-][A-Za-z0-9._-]{0,79}$') }
function Test-Uuid([string]$s) { return ($s -match '^[0-9a-fA-F-]{36}$') }

function Get-RandomHex([int]$n) {
    $b = New-Object byte[] $n
    $rng = New-Object System.Security.Cryptography.RNGCryptoServiceProvider
    $rng.GetBytes($b); $rng.Dispose()
    return (($b | ForEach-Object { $_.ToString("x2") }) -join "")
}

function New-Id { return (Get-Date -Format "yyyyMMdd-HHmmss") + "-" + (Get-RandomHex 4) }
function Get-Now { return [DateTimeOffset]::UtcNow.ToUnixTimeSeconds() }

function Join-Bytes([byte[]]$a, [byte[]]$b) {
    $r = New-Object byte[] ($a.Length + $b.Length)
    [Array]::Copy($a, 0, $r, 0, $a.Length)
    [Array]::Copy($b, 0, $r, $a.Length, $b.Length)
    return , $r
}

function Get-FullPath([string]$p) { return [IO.Path]::GetFullPath($p).TrimEnd('\', '/') }

function Read-Key([string]$path, [string]$busDir) {
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { Die "cle introuvable : $path (la creer : agent-bus.ps1 keygen)" }
    $kd = Get-FullPath (Split-Path -Parent (Get-FullPath $path))
    $bd = Get-FullPath $busDir
    if (($kd + "\").StartsWith($bd + "\", [StringComparison]::OrdinalIgnoreCase)) {
        Die "la cle ne doit pas etre dans le dossier synchronise : $path"
    }
    $hex = ((Get-Content -LiteralPath $path -Raw) -replace '\s', '')
    if ($hex -notmatch '^[0-9a-fA-F]{64,}$') { Die "cle invalide (64 caracteres hexadecimaux minimum) : $path" }
    if ($hex.Length % 2) { Die "cle invalide (nombre impair de caracteres) : $path" }
    $bytes = New-Object byte[] ($hex.Length / 2)
    for ($i = 0; $i -lt $bytes.Length; $i++) { $bytes[$i] = [Convert]::ToByte($hex.Substring(2 * $i, 2), 16) }
    $script:KeyBytes = $bytes
}

function Get-Hmac([byte[]]$data) {
    $h = New-Object System.Security.Cryptography.HMACSHA256 (, $script:KeyBytes)
    $d = $h.ComputeHash($data); $h.Dispose()
    return (($d | ForEach-Object { $_.ToString("x2") }) -join "")
}

function Write-Atomic([string]$final, [byte[]]$bytes) {
    $tmp = "$final.$TmpExt"
    [IO.File]::WriteAllBytes($tmp, $bytes)
    if (Test-Path -LiteralPath $final) { Remove-Item -LiteralPath $final -Force }
    [IO.File]::Move($tmp, $final)
}

# Format d'un message (prompt ou reponse), en octets exacts (fins de ligne LF) :
#   sig: <hmac hex du reste du fichier>\n
#   cotransfert-agent-bus: 1\n kind: ..\n id: ..\n ts: ..\n session: ..\n exit: ..\n \n <contenu>
function New-Sealed([string]$kind, [string]$id, [string]$session, [string]$exit, [byte[]]$content) {
    $hdr = "cotransfert-agent-bus: $Version`nkind: $kind`nid: $id`nts: $(Get-Now)`nsession: $session`nexit: $exit`n`n"
    $body = Join-Bytes ($Utf8.GetBytes($hdr)) $content
    $sig = [Text.Encoding]::ASCII.GetBytes("sig: " + (Get-Hmac $body) + "`n")
    return , (Join-Bytes $sig $body)
}

function Open-Msg([string]$path, [string]$kind, [string]$id) {
    $r = @{ Ok = $false; Reason = ""; Ts = ""; Session = ""; Exit = ""; Content = (New-Object byte[] 0) }
    $all = [IO.File]::ReadAllBytes($path)
    $nl = [Array]::IndexOf($all, [byte]10)
    if ($nl -lt 0) { $r.Reason = "pas de signature"; return $r }
    $first = [Text.Encoding]::ASCII.GetString($all, 0, $nl).TrimEnd("`r")
    if (-not $first.StartsWith("sig: ")) { $r.Reason = "pas de signature"; return $r }
    $sig = $first.Substring(5)
    $body = New-Object byte[] ($all.Length - $nl - 1)
    [Array]::Copy($all, $nl + 1, $body, 0, $body.Length)
    if ($sig -cne (Get-Hmac $body)) { $r.Reason = "signature invalide"; return $r }
    # entete : jusqu'a la premiere ligne vide
    $end = -1
    for ($i = 0; $i -lt $body.Length - 1; $i++) { if ($body[$i] -eq 10 -and $body[$i + 1] -eq 10) { $end = $i; break } }
    if ($end -lt 0) { $r.Reason = "entete incomplete"; return $r }
    $h = @{}
    foreach ($line in ($Utf8.GetString($body, 0, $end) -split "`n")) {
        $p = $line.IndexOf(": ")
        if ($p -gt 0) { $k = $line.Substring(0, $p); if (-not $h.ContainsKey($k)) { $h[$k] = $line.Substring($p + 2) } }
        elseif ($line.EndsWith(":")) { $k = $line.TrimEnd(":"); if (-not $h.ContainsKey($k)) { $h[$k] = "" } }
    }
    if ($h["cotransfert-agent-bus"] -ne $Version) { $r.Reason = "version de format inconnue"; return $r }
    if ($h["kind"] -ne $kind) { $r.Reason = "type de message inattendu"; return $r }
    if ($h["id"] -ne $id) { $r.Reason = "id signe different du nom du fichier"; return $r }
    $r.Ts = [string]$h["ts"]; $r.Session = [string]$h["session"]; $r.Exit = [string]$h["exit"]
    $c = New-Object byte[] ($body.Length - $end - 2)
    [Array]::Copy($body, $end + 2, $c, 0, $c.Length)
    $r.Content = $c
    $r.Ok = $true
    return $r
}

# Le bus : toujours <dossier du projet>\.agent-bus (cree au besoin, hors de git).
function Set-Bus([string]$w) {
    if ($Bus) { Die "-Bus n'existe plus : le bus est toujours <projet>\$BusName (-Work DIR)" }
    if ($w) {
        if (-not (Test-Path -LiteralPath $w -PathType Container)) { Die "dossier du projet introuvable : $w" }
        $w = Get-FullPath $w
    } else {
        $d = (Get-Location -PSProvider FileSystem).ProviderPath
        $w = $null
        while ($d) {
            if (Test-Path -LiteralPath (Join-Path $d $BusName) -PathType Container) { $w = Get-FullPath $d; break }
            $parent = Split-Path -Parent $d
            if (-not $parent -or $parent -eq $d) { break }
            $d = $parent
        }
        if (-not $w) { Die "aucun dossier $BusName ici ni au-dessus : lancer depuis le dossier du projet, ou -Work DIR" }
    }
    $script:Work = $w
    $script:Bus = Join-Path $w $BusName
    foreach ($d in @((Join-Path $script:Bus "inbox"), (Join-Path $script:Bus "outbox"))) {
        if (-not (Test-Path -LiteralPath $d)) { New-Item -ItemType Directory -Path $d | Out-Null }
    }
    $gi = Join-Path $script:Bus ".gitignore"
    if (-not (Test-Path -LiteralPath $gi)) { [IO.File]::WriteAllBytes($gi, [Text.Encoding]::ASCII.GetBytes("*`n")) }
    $si = Join-Path $w ".cotransfert\.syncignore"
    if ((Test-Path -LiteralPath $si) -and -not (Select-String -LiteralPath $si -Pattern "abtmp" -SimpleMatch -Quiet)) {
        Log "attention : ajouter la ligne *.abtmp a $si (fichiers en cours d'ecriture)"
    }
}

# Chemin absolu Windows -> forme des regles de permission de Claude Code (//c/Users/...).
function ConvertTo-RulePath([string]$p) {
    $p = (Get-FullPath $p) -replace '\\', '/'
    if ($p -match '^([A-Za-z]):(.*)$') { $p = "/" + $Matches[1].ToLowerInvariant() + $Matches[2] }
    return "/" + $p
}

# --- keygen ---------------------------------------------------------------------

function Invoke-Keygen {
    if ((Test-Path -LiteralPath $Key) -and -not $Force) { Die "la cle existe deja : $Key (-Force pour la remplacer)" }
    $dir = Split-Path -Parent $Key
    if ($dir -and -not (Test-Path -LiteralPath $dir)) { New-Item -ItemType Directory -Path $dir | Out-Null }
    if ($Import) {
        Say "Coller la cle (64 caracteres hexadecimaux) puis Entree :"
        $k = ([Console]::In.ReadLine()) -replace '\s', ''
        if ($k -notmatch '^[0-9a-fA-F]{64,}$') { Die "cle invalide" }
    } else {
        $k = Get-RandomHex 32
    }
    Write-Atomic $Key ([Text.Encoding]::ASCII.GetBytes($k + "`n"))
    Say "Cle enregistree : $Key"
    if (-not $Import) {
        Say "A installer sur l'AUTRE poste (agent-bus keygen -Import), par un moyen"
        Say "qui ne passe PAS par le dossier synchronise ni par le hub :"
        Write-Output $k
    }
}

# --- ask (poste A) --------------------------------------------------------------

function Invoke-Ask {
    Set-Bus $Work
    Read-Key $Key $Bus
    $session = $Resume
    if ($Continue) {
        $ls = Join-Path $ConfDir "last-session"
        if (-not (Test-Path -LiteralPath $ls)) { Die "aucune session precedente" }
        $session = (Get-Content -LiteralPath $ls -Raw).Trim()
    }
    if ($session -and -not (Test-Uuid $session)) { Die "session invalide : $session" }
    $to = if ($Timeout -lt 0) { 0 } else { $Timeout }

    if ($File) { $content = [IO.File]::ReadAllBytes((Get-FullPath $File)) }
    elseif ($Prompt -and $Prompt.Count -gt 0) { $content = $Utf8.GetBytes(($Prompt -join " ") + "`n") }
    elseif ([Console]::IsInputRedirected) { $content = $Utf8.GetBytes([Console]::In.ReadToEnd()) }
    else { Die "aucun prompt (argument, -File ou entree standard)" }
    if ($content.Length -eq 0) { Die "prompt vide" }

    $inbox = Join-Path $Bus "inbox"; $outbox = Join-Path $Bus "outbox"
    foreach ($d in @($inbox, $outbox)) { if (-not (Test-Path -LiteralPath $d)) { New-Item -ItemType Directory -Path $d | Out-Null } }
    $id = New-Id
    $mine = Join-Path $inbox "$id.md"
    Write-Atomic $mine (New-Sealed "prompt" $id $session "" $content)
    $suffix = if ($session) { " (session $session)" } else { "" }
    Say "prompt $id depose$suffix"
    if ($NoWait) { Write-Output $id; exit 0 }

    $res = Join-Path $outbox "$id.md"; $rej = Join-Path $outbox "$id.rejected"; $run = Join-Path $outbox "$id.running"
    $start = Get-Now; $seen = $false
    while (-not (Test-Path -LiteralPath $res)) {
        if (Test-Path -LiteralPath $rej) {
            $why = (Get-Content -LiteralPath $rej -Raw); if ($why.Length -gt 300) { $why = $why.Substring(0, 300) }
            Say ("agent-bus: prompt refuse par l'autre poste : " + $why.Trim())
            if (-not $Keep) { Remove-Item -LiteralPath $mine -Force -ErrorAction SilentlyContinue }
            exit 3
        }
        if (-not $seen -and (Test-Path -LiteralPath $run)) { $seen = $true; Say "pris en charge par l'autre poste..." }
        if ($to -gt 0 -and ((Get-Now) - $start) -ge $to) {
            Die "pas de reponse apres ${to}s (le prompt reste dans inbox\)" 124
        }
        Start-Sleep -Seconds 1
    }

    $m = Open-Msg $res "result" $id
    if (-not $m.Ok) { Die ("REPONSE REJETEE (" + $m.Reason + ") : elle n'a pas ete produite par l'autre poste") 3 }
    $out = [Console]::OpenStandardOutput()
    $out.Write($m.Content, 0, $m.Content.Length); $out.Flush()
    if (Test-Uuid $m.Session) {
        if (-not (Test-Path -LiteralPath $ConfDir)) { New-Item -ItemType Directory -Path $ConfDir | Out-Null }
        Write-Atomic (Join-Path $ConfDir "last-session") ([Text.Encoding]::ASCII.GetBytes($m.Session + "`n"))
        Say ("session " + $m.Session + " (suite : agent-bus.ps1 ask -c ...)")
    }
    if (-not $Keep) { Remove-Item -LiteralPath $mine -Force -ErrorAction SilentlyContinue }
    if ($m.Exit -match '^\d+$') { exit ([int]$m.Exit) } else { exit 1 }
}

# --- run (poste B) --------------------------------------------------------------

# Guillemets selon les regles de CommandLineToArgvW.
function Quote-Arg([string]$a) {
    if ($a -eq "") { return '""' }
    if ($a -notmatch '[\s"]') { return $a }
    $q = $a -replace '(\\*)"', '$1$1\"'
    $q = $q -replace '(\\+)$', '$1$1'
    return '"' + $q + '"'
}

function Invoke-Agent([string]$promptFile, [string]$id, [string]$session, [bool]$fresh, [string]$outFile, [string]$errFile) {
    if ($AgentCmd) {
        $exe = $env:ComSpec
        $argline = '/d /s /c "' + $AgentCmd + '"'
        $env:AGENT_BUS_ID = $id; $env:AGENT_BUS_SESSION = $session
    } else {
        $sflag = if ($fresh) { "--session-id" } else { "--resume" }
        # L'agent travaille a cote du bus : ni le bus ni la cle ne lui sont accessibles.
        $kr = ConvertTo-RulePath (Split-Path -Parent (Get-FullPath $Key))
        $cargs = @("-p", $sflag, $session, "--permission-mode", $PermissionMode, "--allowedTools", $Tools,
                   "--disallowedTools", "Read(./$BusName/**)", "Edit(./$BusName/**)", "Read($kr/**)", "Edit($kr/**)")
        $joined = ($cargs | ForEach-Object { Quote-Arg $_ }) -join " "
        if ($script:ClaudePath -match '\.(cmd|bat)$') {
            $exe = $env:ComSpec
            $argline = '/d /s /c "' + (Quote-Arg $script:ClaudePath) + " " + $joined + '"'
        } else {
            $exe = $script:ClaudePath; $argline = $joined
        }
    }
    try {
        $p = Start-Process -FilePath $exe -ArgumentList $argline -WorkingDirectory $Work -NoNewWindow -PassThru `
            -RedirectStandardInput $promptFile -RedirectStandardOutput $outFile -RedirectStandardError $errFile
    } catch {
        [IO.File]::WriteAllText($errFile, "lancement impossible : " + $_.Exception.Message)
        return 127
    } finally {
        Remove-Item Env:\AGENT_BUS_ID, Env:\AGENT_BUS_SESSION -ErrorAction SilentlyContinue
    }
    $null = $p.Handle   # sans cela, ExitCode reste vide sous PowerShell 5.1
    if ($script:RunTimeout -gt 0) {
        if (-not $p.WaitForExit($script:RunTimeout * 1000)) {
            & taskkill.exe /T /F /PID $p.Id 2>&1 | Out-Null
            $p.WaitForExit()
            return 124
        }
    }
    $p.WaitForExit()
    return $p.ExitCode
}

function Add-Done([string]$id) {
    [void]$script:Done.Add($id)
    [IO.File]::AppendAllText($script:DoneFile, $id + "`n")
}

function Write-Rejected([string]$id, [string]$why) {
    Log "REFUS $id : $why"
    Add-Done $id
    Write-Atomic (Join-Path $script:Outbox "$id.rejected") ($Utf8.GetBytes($why + "`n"))
}

function Invoke-Handle([string]$path, [string]$id) {
    if (-not (Test-Id $id)) { Log "ignore (nom de fichier invalide) : $path"; Add-Done $id; return }
    $m = Open-Msg $path "prompt" $id
    if (-not $m.Ok) { Write-Rejected $id $m.Reason; return }
    if ($m.Ts -notmatch '^\d+$') { Write-Rejected $id "horodatage invalide"; return }
    $now = Get-Now; $ts = [long]$m.Ts
    if (($now - $ts) -gt $MaxAge) { Write-Rejected $id "prompt trop ancien"; return }
    if (($ts - $now) -gt 300) { Write-Rejected $id "horodatage dans le futur"; return }
    if (-not $m.Session) { $session = [guid]::NewGuid().ToString(); $fresh = $true }
    elseif (Test-Uuid $m.Session) { $session = $m.Session; $fresh = $false }
    else { Write-Rejected $id "session invalide"; return }

    # Marque AVANT d'executer : un prompt ne tourne jamais deux fois (meme apres un arret brutal).
    Add-Done $id
    $running = Join-Path $script:Outbox "$id.running"
    [IO.File]::WriteAllBytes($running, (New-Object byte[] 0))
    $pf = Join-Path $script:Tmp "prompt"; $of = Join-Path $script:Tmp "out"; $ef = Join-Path $script:Tmp "err"
    [IO.File]::WriteAllBytes($pf, $m.Content)
    Log "execution $id (session $session)"
    $code = Invoke-Agent $pf $id $session $fresh $of $ef
    $o = if (Test-Path -LiteralPath $of) { [IO.File]::ReadAllBytes($of) } else { New-Object byte[] 0 }
    $e = if (Test-Path -LiteralPath $ef) { [IO.File]::ReadAllBytes($ef) } else { New-Object byte[] 0 }
    Write-Atomic (Join-Path $script:Outbox "$id.md") (New-Sealed "result" $id $session ([string]$code) (Join-Bytes $o $e))
    Remove-Item -LiteralPath $running -Force -ErrorAction SilentlyContinue
    Log "termine $id (code $code)"
}

function Invoke-Purge {   # reponses lues : le poste A a retire son prompt
    foreach ($f in @(Get-ChildItem -LiteralPath $script:Outbox -File -ErrorAction SilentlyContinue)) {
        if ($f.Extension -ne ".md" -and $f.Extension -ne ".rejected") { continue }
        $i = $f.BaseName
        if (Test-Path -LiteralPath (Join-Path $script:Inbox "$i.md")) { continue }
        if ($script:Done.Contains($i)) { Remove-Item -LiteralPath $f.FullName -Force -ErrorAction SilentlyContinue }
    }
}

function Invoke-Run {
    if (-not $Work) { Die "-Work DIR (dossier du projet, ou l'agent travaille) est requis" }
    Set-Bus $Work
    if ($PermissionMode -eq "bypassPermissions") { Die "-PermissionMode bypassPermissions est refuse" }
    $script:RunTimeout = if ($Timeout -lt 0) { 3600 } else { $Timeout }
    if (-not $AgentCmd) {
        $c = Get-Command claude -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
        if (-not $c) { Die "claude introuvable (ou -AgentCmd)" }
        $script:ClaudePath = $c.Source
    }
    Read-Key $Key $Bus

    $sha = [Security.Cryptography.SHA256]::Create()
    $hash = (($sha.ComputeHash($Utf8.GetBytes($Bus.ToLowerInvariant())) | Select-Object -First 8 |
              ForEach-Object { $_.ToString("x2") }) -join "")
    $state = Join-Path $StateRoot $hash
    $script:Inbox = Join-Path $Bus "inbox"; $script:Outbox = Join-Path $Bus "outbox"
    $script:Tmp = Join-Path $state "tmp"
    foreach ($d in @($state, $script:Tmp, $script:Inbox, $script:Outbox)) {
        if (-not (Test-Path -LiteralPath $d)) { New-Item -ItemType Directory -Path $d | Out-Null }
    }
    # Verrou : fichier tenu ouvert en exclusif, libere tout seul si le runner s'arrete.
    try {
        $script:LockStream = [IO.File]::Open((Join-Path $state "run.lock"), "OpenOrCreate", "ReadWrite", "None")
    } catch { Die "un runner tourne deja sur ce bus" }
    $script:DoneFile = Join-Path $state "done"
    $script:Done = New-Object 'System.Collections.Generic.HashSet[string]'
    if (Test-Path -LiteralPath $script:DoneFile) {
        foreach ($l in [IO.File]::ReadAllLines($script:DoneFile)) { if ($l) { [void]$script:Done.Add($l) } }
    }

    $agentInfo = if ($AgentCmd) { " agent=$AgentCmd" } else { "" }
    Log "runner pret : projet=$Work (bus $BusName)$agentInfo"
    if (-not $AgentCmd) { Log "outils autorises : $Tools (mode $PermissionMode)" }
    while ($true) {
        foreach ($f in @(Get-ChildItem -LiteralPath $script:Inbox -File -ErrorAction SilentlyContinue | Sort-Object Name)) {
            if ($f.Extension -ne ".md") { continue }
            if ($script:Done.Contains($f.BaseName)) { continue }
            Invoke-Handle $f.FullName $f.BaseName
        }
        Invoke-Purge
        if ($Once) { break }
        Start-Sleep -Seconds $Interval
    }
}

function Show-Usage {
    Say "Usage :"
    Say "  agent-bus.ps1 keygen [-Key FICHIER] [-Import] [-Force]"
    Say "  agent-bus.ps1 ask    [-Work DIR] [-c | -Resume SESSION] [-File F | ""prompt""] [-NoWait] [-Keep] [-Timeout S]"
    Say "  agent-bus.ps1 run    -Work DIR [-Tools LISTE] [-PermissionMode MODE]"
    Say "                       [-AgentCmd CMD] [-Timeout S] [-MaxAge S] [-Interval S] [-Once]"
    Say "Bus : toujours <projet>\$BusName ; sans -Work, ask le cherche en remontant depuis le dossier courant."
    Say "Cle par defaut : $ConfDir\key"
    exit 2
}

switch ($Command) {
    "keygen" { Invoke-Keygen }
    "ask"    { Invoke-Ask }
    "run"    { Invoke-Run }
    default  { Show-Usage }
}
