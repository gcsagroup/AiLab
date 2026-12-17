# Run on Windows with Git and Go 1.25 or later.
param([string]$Go = 'go')
$ErrorActionPreference = 'Stop'
Push-Location $PSScriptRoot
try {
    $env:CGO_ENABLED = '0'
    $env:GOOS = 'windows'
    $env:GOARCH = 'amd64'
    $dest = New-Item -ItemType Directory -Force '../../apps/windows-ui/hf/bin'
    $module = & $Go list -mod=readonly -m -f '{{.Dir}}' github.com/ollama/ollama
    if (!$module) {
        & $Go mod download github.com/ollama/ollama
        $module = & $Go list -mod=readonly -m -f '{{.Dir}}' github.com/ollama/ollama
    }
    if (!$module -or $LASTEXITCODE) { throw 'Cannot locate the pinned Ollama converter.' }
    $buildDir = New-Item -ItemType Directory (Join-Path ([IO.Path]::GetTempPath()) ('ailab-hf-build-' + [guid]::NewGuid()))
    Copy-Item -LiteralPath 'main.go','go.mod','go.sum' -Destination $buildDir.FullName
    $sources = New-Item -ItemType Directory (Join-Path $buildDir 'internal/ollamaconvert') -Force
    Get-ChildItem (Join-Path $module 'convert') -Filter '*.go' | Where-Object Name -NotLike '*_test.go' |
        Copy-Item -Destination $sources.FullName
    Push-Location $buildDir
    try {
        & git apply --no-index --directory=internal/ollamaconvert (Join-Path $PSScriptRoot 'float32.patch')
        if ($LASTEXITCODE) { throw 'Applying the pinned converter precision patch failed.' }
        & $Go build -mod=readonly -trimpath -ldflags '-s -w' -o (Join-Path $dest 'hf-to-gguf.exe') .
        if ($LASTEXITCODE) { throw 'Building the GGUF converter failed.' }
        $modules = & $Go list -deps -f '{{if .Module}}{{.Module.Path}} {{.Module.Version}}|{{.Module.Dir}}{{end}}' .
        if ($LASTEXITCODE) { throw 'Listing converter dependencies failed.' }
        $sdk = & $Go env GOROOT
        $notices = [System.Text.StringBuilder]::new()
        [void]$notices.AppendLine('Go runtime').AppendLine([IO.File]::ReadAllText((Join-Path $sdk 'LICENSE')))
        foreach ($entry in ($modules | Where-Object { $_ -and !$_.StartsWith('ailab/') } | Sort-Object -Unique)) {
            $label, $directory = $entry.Split('|')
            $licenses = Get-ChildItem -LiteralPath $directory -File | Where-Object Name -Match '^(LICEN[CS]E|COPYING|NOTICE)([.-].*)?$'
            if (!$licenses) { throw "Missing license for $label" }
            foreach ($file in $licenses) {
                [void]$notices.AppendLine().AppendLine($label).AppendLine([IO.File]::ReadAllText($file.FullName))
            }
        }
        [IO.File]::WriteAllText((Join-Path $dest 'THIRD-PARTY-NOTICES.txt'), $notices.ToString(), [Text.UTF8Encoding]::new($false))
    } finally {
        Pop-Location
        if ($buildDir.Parent.FullName -eq [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\') -and $buildDir.Name -match '^ailab-hf-build-[a-f0-9-]{36}$') {
            Remove-Item -LiteralPath $buildDir.FullName -Recurse -Force
        }
    }
} finally {
    Pop-Location
}
