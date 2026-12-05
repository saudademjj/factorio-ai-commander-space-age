param(
    [Parameter(Mandatory)][string]$ExtractedPackage,
    [Parameter(Mandatory)][string]$EvidenceFile
)
$ErrorActionPreference='Stop'
[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false)
$package=(Resolve-Path $ExtractedPackage).Path
if ($env:FAI_RCON_HOST -ne '127.0.0.1' -or !$env:FAI_RCON_PASSWORD_FILE -or !$env:FAI_STATE_FILE) {
    throw 'Configure an isolated loopback save, password file and ledger before the smoke test'
}
if (Test-Path (Join-Path (Split-Path -Parent $env:FAI_STATE_FILE) 'worlds\nauvis.world.json')) {
    throw 'The isolated smoke ledger must begin empty'
}
$oldPath=$env:PATH
$oldHome=$env:FAI_HOME
$oldTiming=$env:FAI_TIMING
$proc=$null
Push-Location $package
try {
    $env:PATH="$env:windir\System32;$env:windir"
    $env:FAI_HOME=$package
    $env:FAI_TIMING='1'
    if(Get-Command python,python3,py -ErrorAction SilentlyContinue) {
        throw 'Python is still resolvable on the smoke PATH'
    }
    & "$package\fai.exe" --help
    if($LASTEXITCODE) { throw 'CLI help failed' }
    & "$package\fai-setup.exe" --help
    if($LASTEXITCODE) { throw 'Setup help failed' }
    & "$package\fai-agent.exe" --help
    if($LASTEXITCODE) { throw 'Agent help failed' }
    $ping=& "$package\fai-rcon.exe" ping
    if($LASTEXITCODE -or $ping[0] -notmatch '"mod":"0\.2\.7"') {throw 'RCON/mod compatibility failed'}
    $info=[Diagnostics.ProcessStartInfo]::new("$package\fai-mcp.exe")
    $info.UseShellExecute=$false
    $info.WorkingDirectory=$package
    $info.RedirectStandardInput=$true
    $info.RedirectStandardOutput=$true
    $info.StandardOutputEncoding=[Text.UTF8Encoding]::new($false)
    $proc=[Diagnostics.Process]::Start($info)
    function Invoke-Mcp([hashtable]$msg) {
        $msg.jsonrpc='2.0'
        $proc.StandardInput.WriteLine(($msg | ConvertTo-Json -Compress -Depth 20))
        $proc.StandardInput.Flush()
        if (!$msg.ContainsKey('id')) { return }
        $read=$proc.StandardOutput.ReadLineAsync()
        if (!$read.Wait(120000)) {throw "Timeout at $($msg.method)"}
        $reply=$read.Result | ConvertFrom-Json -Depth 100
        if ($reply.id -ne $msg.id -or $reply.error) { throw "Unexpected response at $($msg.method)" }
        return $reply.result
    }
    $init=Invoke-Mcp @{id=1;method='initialize';params=@{protocolVersion='2025-06-18';capabilities=@{};clientInfo=@{name='standalone-smoke';version='1'}}}
    Invoke-Mcp @{method='notifications/initialized'}
    $catalog=(Invoke-Mcp @{id=2;method='tools/list'}).tools.name
    if($catalog -notcontains 'plan_logistics' -or $catalog -notcontains 'calc_ratio') {throw 'MCP catalog missing expected tool'}
    $calc=Invoke-Mcp @{id=3;method='tools/call';params=@{name='calc_ratio';arguments=@{product='electronic-circuit';rate=1.5;machine_tier='assembling-machine-2'}}}
    $ratio=$calc.content[0].text | ConvertFrom-Json -Depth 20
    if($calc.isError -or $ratio.steps.Count -ne 2 -or $ratio.inputs.'copper-plate' -ne 2.25 -or $ratio.inputs.'iron-plate' -ne 1.5) {throw 'Recipe solve result differs'}
    $dash=Invoke-Mcp @{id=5;method='tools/call';params=@{name='world_observe';arguments=@{}}}
    $dashboard=$dash.content[0].text | ConvertFrom-Json -Depth 30
    if($catalog -notcontains 'world_observe' -or $dash.isError -or !$dashboard.t -or !$dashboard.res){throw 'Live default dashboard failed'}
    $supply=Invoke-Mcp @{id=4;method='tools/call';params=@{name='plan_logistics';arguments=@{kind='mining';spec=@{items=@('iron-ore');x=-5;y=40;direction='E';rate=1.0;build_mode='instant'}}}}
    $result=$supply.content[0].text | ConvertFrom-Json -Depth 40
    if($supply.isError -or !$result.ok -or !$result.job) {throw "Supply did not submit: $($supply.content[0].text)"}
    $jobArg='{"id":'+$result.job+'}'
    $job=& "$package\fai-rcon.exe" call job_status $jobArg | Out-String | ConvertFrom-Json
    if($job.state -ne 'done' -or $job.counts.done -ne $result.entities) {throw 'Supply job did not finish'}
    $observed=& "$package\fai-rcon.exe" call inspect_entities '{"position":{"x":-18,"y":40},"radius":48,"names":["electric-mining-drill","transport-belt"],"surface":"nauvis"}' | Out-String | ConvertFrom-Json
    if (($observed.entities | Where-Object name -eq 'electric-mining-drill').Count -lt 2 -or
        ($observed.entities | Where-Object name -eq 'transport-belt').Count -lt 1) { throw 'No actual mine and belt in the game' }
    $evidence=@{python_on_path=$false;server=($ping[0] | ConvertFrom-Json);mcp=$init;tools=$catalog;recipe=$ratio;dashboard=$dashboard;supply=$result;job=$job;physical_entities=$observed.entities.Count}
    $text=$evidence | ConvertTo-Json -Depth 50
    [IO.File]::WriteAllText($EvidenceFile,$text,[Text.UTF8Encoding]::new($false))
    Write-Output "Standalone (clean PATH) smoke passed, installed $($job.counts.done) entities."
} finally {
    if($proc) {
        $proc.StandardInput.Close()
        if (!$proc.WaitForExit(10000)) { $proc.Kill(); [void]$proc.WaitForExit(10000) }
        $proc.Dispose()
    }
    Pop-Location
    $env:PATH=$oldPath
    $env:FAI_HOME=$oldHome
    $env:FAI_TIMING=$oldTiming
}
