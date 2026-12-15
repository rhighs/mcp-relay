& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    $repo = 'https://github.com/rhighs/mcp-relay'
    $version = 'latest'
    if ($env:MCP_RELAY_VERSION) { $version = $env:MCP_RELAY_VERSION }
    if ($env:MCP_RELAY_INSTALL_DIR) {
        $dir = $env:MCP_RELAY_INSTALL_DIR
    } else {
        if (-not $env:LOCALAPPDATA) {
            throw 'LOCALAPPDATA is not set; set MCP_RELAY_INSTALL_DIR.'
        }
        $dir = Join-Path $env:LOCALAPPDATA 'Programs\mcp-relay'
    }
    if ($env:MCP_RELAY_RELEASE_BASE_URL) {
        $base = $env:MCP_RELAY_RELEASE_BASE_URL.TrimEnd('/')
    } elseif ($version -eq 'latest') {
        $base = "$repo/releases/latest/download"
    } else {
        $base = "$repo/releases/download/v" + $version.TrimStart('v')
    }

    $arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
    switch ($arch) {
        'X64' { $target = 'windows-x86_64' }
        'Arm64' { $target = 'windows-arm64' }
        default {
            throw "Unsupported platform: Windows $arch. Supported targets: windows-x86_64 and windows-arm64. Build from source instead: cargo install --git $repo --locked"
        }
    }

    $asset = "mcp-relay-$target.exe"
    $tmp = Join-Path $env:TEMP ('mcp-relay-install-' + [guid]::NewGuid())
    New-Item -ItemType Directory -Path $tmp | Out-Null
    try {
        $download = Join-Path $tmp $asset
        $sums = Join-Path $tmp 'checksums.txt'
        Invoke-WebRequest -UseBasicParsing -Uri "$base/$asset" -OutFile $download
        Invoke-WebRequest -UseBasicParsing -Uri "$base/checksums.txt" -OutFile $sums

        $expected = @(Get-Content -LiteralPath $sums | ForEach-Object {
            $fields = -split $_
            if ($fields.Count -eq 2 -and $fields[1].TrimStart('*') -eq $asset) { $fields[0] }
        })
        if ($expected.Count -ne 1) {
            throw "checksums.txt must contain exactly one entry for $asset; refusing to install."
        }
        $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $download).Hash
        if ($actual -ne $expected[0]) {
            throw "Checksum mismatch for ${asset}: expected $($expected[0]), got $actual; refusing to install."
        }

        New-Item -ItemType Directory -Force -Path $dir | Out-Null
        $exe = Join-Path $dir 'mcp-relay.exe'
        $stage = Join-Path $dir ".mcp-relay.tmp.$PID.exe"
        $old = $null
        $moved = $false
        try {
            Copy-Item -LiteralPath $download -Destination $stage -Force
            if (Test-Path -LiteralPath $exe) {
                $old = Join-Path $dir ('mcp-relay.old-' + [guid]::NewGuid() + '.exe')
                Move-Item -LiteralPath $exe -Destination $old
                $moved = $true
            }
            Move-Item -LiteralPath $stage -Destination $exe
        } catch {
            if ($moved) { Move-Item -LiteralPath $old -Destination $exe }
            Remove-Item -LiteralPath $stage -Force -ErrorAction SilentlyContinue
            throw "Could not write $exe; the previous binary was kept."
        }
        foreach ($stale in @(Get-ChildItem -LiteralPath $dir -Filter 'mcp-relay.old-*.exe')) {
            try { Remove-Item -LiteralPath $stale.FullName -Force } catch { }
        }
        Write-Host "Installed $exe"

        $normalized = [Environment]::ExpandEnvironmentVariables($dir).TrimEnd('\')
        if ($env:MCP_RELAY_NO_MODIFY_PATH -ne '1' -and $env:MCP_RELAY_NO_MODIFY_PATH -ne 'true') {
            $notify = $false
            $envKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
            if (-not $envKey) {
                $envKey = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
            }
            try {
                $rawPath = [string]$envKey.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
                $present = @($rawPath -split ';' | Where-Object {
                    $_ -and ([Environment]::ExpandEnvironmentVariables($_).TrimEnd('\') -ieq $normalized)
                }).Count -gt 0
                if (-not $present) {
                    $updated = $dir
                    if ($rawPath) { $updated = $rawPath.TrimEnd(';') + ';' + $dir }
                    $envKey.SetValue('Path', $updated, [Microsoft.Win32.RegistryValueKind]::ExpandString)
                    Write-Host "Added $dir to your user PATH"
                    $notify = $true
                }
            } finally {
                $envKey.Close()
            }
            if ($notify) {
                if (-not ('McpRelay.NativeEnv' -as [type])) {
                    Add-Type -Namespace McpRelay -Name NativeEnv -MemberDefinition '[DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Unicode)] public static extern IntPtr SendMessageTimeout(IntPtr hWnd, uint Msg, UIntPtr wParam, string lParam, uint fuFlags, uint uTimeout, out UIntPtr lpdwResult);'
                }
                $broadcastResult = [UIntPtr]::Zero
                [void][McpRelay.NativeEnv]::SendMessageTimeout([IntPtr]0xffff, 0x1A, [UIntPtr]::Zero, 'Environment', 2, 5000, [ref]$broadcastResult)
            }
        }
        if (@($env:Path -split ';' | Where-Object { $_ -and ([Environment]::ExpandEnvironmentVariables($_).TrimEnd('\') -ieq $normalized) }).Count -eq 0) {
            $env:Path = "$dir;$env:Path"
        }

        $useVault = $env:MCP_RELAY_VAULT -eq '1' -or $env:MCP_RELAY_VAULT -eq 'true'
        if ($env:MCP_RELAY_NO_PROMPT -eq '1' -or $env:MCP_RELAY_NO_PROMPT -eq 'true') {
            if ($useVault) {
                Write-Host "Skipping setup (MCP_RELAY_NO_PROMPT=$env:MCP_RELAY_NO_PROMPT); run: mcp-relay init --vault; mcp-relay service install"
            } else {
                Write-Host "Skipping setup (MCP_RELAY_NO_PROMPT=$env:MCP_RELAY_NO_PROMPT); run: mcp-relay init; mcp-relay service install"
            }
            return
        }
        if ($useVault) {
            & $exe init --vault
        } else {
            & $exe init
        }
        if ($LASTEXITCODE -ne 0) { throw "mcp-relay init failed with exit code $LASTEXITCODE" }
        & $exe service install
        if ($LASTEXITCODE -ne 0) { throw "mcp-relay service install failed with exit code $LASTEXITCODE" }
    } finally {
        Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
    }
}
