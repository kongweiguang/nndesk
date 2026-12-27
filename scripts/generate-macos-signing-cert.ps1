# @author kongweiguang
<#
.SYNOPSIS
    在 PowerShell（.NET）中生成 macOS 长期固定代码签名自签证书，不依赖 OpenSSL 或 Git Bash。

.DESCRIPTION
    生成的证书包含 Code Signing EKU、Digital Signature KeyUsage 与 BasicConstraints=CA:FALSE，
    导出的 PKCS#12（P12）可直接用于 GitHub Actions Secrets：
      MACOS_SIGNING_P12_BASE64  <- p12-base64.txt
      MACOS_SIGNING_P12_PASSWORD <- p12-password.txt
    证书与私钥是 macOS TCC 授权的稳定身份，严禁提交到仓库；更换证书会导致用户需要重新授权。

.PARAMETER OutputDir
    输出目录，默认当前目录下的 macos-signing。
.PARAMETER CommonName
    证书 CN，默认 "nnDesk Release Signing"，必须与打包导入脚本默认值一致（或设置 MACOS_SIGNING_CERT_CN）。
.PARAMETER Days
    有效期天数，默认 36500（100 年）；证书过期后无法原地续期而不改变签名身份。
.PARAMETER Force
    覆盖已存在的证书；会更换签名身份并导致旧版本 TCC 授权失效，仅在确认轮换时使用。
#>

[CmdletBinding()]
param(
    [string]$OutputDir = 'macos-signing',
    [string]$CommonName = 'nnDesk Release Signing',
    [int]$Days = 36500,
    [switch]$Force
)

$ErrorActionPreference = 'Stop'

if ($CommonName -notmatch '^[A-Za-z0-9._ ()-]+$') {
    throw 'CommonName 仅允许字母、数字、空格、点、下划线、连字符与括号'
}
if ($Days -lt 365) {
    throw 'Days 必须大于等于 365'
}

$outFull = [System.IO.Path]::GetFullPath($OutputDir)
$p12Path = Join-Path $outFull 'nndesk-macos-signing.p12'
$crtPath = Join-Path $outFull 'nndesk-macos-signing.crt'
$base64Path = Join-Path $outFull 'p12-base64.txt'
$passwordPath = Join-Path $outFull 'p12-password.txt'
$infoPath = Join-Path $outFull 'cert-info.txt'

if ((-not $Force) -and ((Test-Path -LiteralPath $p12Path) -or (Test-Path -LiteralPath $crtPath))) {
    throw "输出目录已存在签名证书: $outFull；如确需更换签名身份请显式传入 -Force"
}

$directoryExisted = Test-Path -LiteralPath $outFull
if (-not $directoryExisted) {
    New-Item -ItemType Directory -Path $outFull | Out-Null
}

try {
    $rng = [System.Security.Cryptography.RandomNumberGenerator]::Create()
    $passwordBytes = New-Object byte[] 24
    $rng.GetBytes($passwordBytes)
    $rng.Dispose()
    $password = -join ($passwordBytes | ForEach-Object { $_.ToString('x2') })

    $rsa = [System.Security.Cryptography.RSACryptoServiceProvider]::new(3072)
    $rsa.PersistKeyInCsp = $false

    $dn = [System.Security.Cryptography.X509Certificates.X500DistinguishedName]::new("CN=$CommonName")
    $request = [System.Security.Cryptography.X509Certificates.CertificateRequest]::new(
        $dn,
        $rsa,
        [System.Security.Cryptography.HashAlgorithmName]::SHA256,
        [System.Security.Cryptography.RSASignaturePadding]::Pkcs1
    )

    # X509ExtensionCollection.Add 返回 int 下标（0..3），PowerShell 会把未接住的返回值直接输出到 stdout，
    # 必须统一用 [void] 丢弃，避免脚本输出混入多余的 0/1/2/3 数字行。
    [void]$request.CertificateExtensions.Add(
        [System.Security.Cryptography.X509Certificates.X509BasicConstraintsExtension]::new($false, $false, 0, $true)
    )
    [void]$request.CertificateExtensions.Add(
        [System.Security.Cryptography.X509Certificates.X509KeyUsageExtension]::new(
            [System.Security.Cryptography.X509Certificates.X509KeyUsageFlags]::DigitalSignature,
            $true
        )
    )
    $codeSigningOids = [System.Security.Cryptography.OidCollection]::new()
    [void]$codeSigningOids.Add(
        [System.Security.Cryptography.Oid]::new('1.3.6.1.5.5.7.3.3', 'Code Signing')
    )
    [void]$request.CertificateExtensions.Add(
        [System.Security.Cryptography.X509Certificates.X509EnhancedKeyUsageExtension]::new($codeSigningOids, $true)
    )
    [void]$request.CertificateExtensions.Add(
        [System.Security.Cryptography.X509Certificates.X509SubjectKeyIdentifierExtension]::new($request.PublicKey, $false)
    )

    $certificate = $request.CreateSelfSigned(
        [DateTimeOffset]::UtcNow.AddDays(-1),
        [DateTimeOffset]::UtcNow.AddDays($Days)
    )
    try {
        $p12Bytes = $certificate.Export(
            [System.Security.Cryptography.X509Certificates.X509ContentType]::Pkcs12,
            $password
        )
        # 统一用 LF 换行，避免 InsertLineBreaks 的 CRLF 与拼接处 LF 混用。
        $pemBody = [Convert]::ToBase64String(
            $certificate.RawData,
            [Base64FormattingOptions]::InsertLineBreaks
        ) -replace "`r`n", "`n"
        $pem = "-----BEGIN CERTIFICATE-----`n$pemBody`n-----END CERTIFICATE-----`n"
        $sha1 = $certificate.Thumbprint.ToUpperInvariant()
        # 与 Bash 版 openssl x509 -enddate 输出格式（如 "Dec 27 15:00:00 2126 GMT"）保持一致。
        $notAfterText = $certificate.NotAfter.ToUniversalTime().ToString(
            'MMM d HH:mm:ss yyyy',
            [System.Globalization.CultureInfo]::InvariantCulture
        ) + ' GMT'
    }
    finally {
        $certificate.Dispose()
    }

    [System.IO.File]::WriteAllBytes($p12Path, $p12Bytes)
    [System.IO.File]::WriteAllText($crtPath, $pem, [System.Text.Encoding]::ASCII)
    [System.IO.File]::WriteAllText(
        $base64Path,
        [Convert]::ToBase64String($p12Bytes),
        [System.Text.Encoding]::ASCII
    )
    [System.IO.File]::WriteAllText($passwordPath, $password, [System.Text.Encoding]::ASCII)
    $infoText = @(
        "COMMON_NAME=$CommonName",
        "CERT_SHA1=$sha1",
        "NOT_AFTER=$notAfterText"
    ) -join "`r`n"
    [System.IO.File]::WriteAllText($infoPath, "$infoText`r`n", [System.Text.Encoding]::ASCII)
    $password = $null
    $p12Bytes = $null
}
finally {
    if ($null -ne $rsa) { $rsa.Dispose() }
    if (-not $directoryExisted) {
        # 输出目录在失败时保留已写出的证书文件不可取；仅在目录为空时尝试清理，避免删掉用户数据。
        if ((Test-Path -LiteralPath $outFull) -and -not (Get-ChildItem -LiteralPath $outFull -Force | Select-Object -First 1)) {
            Remove-Item -LiteralPath $outFull -Force
        }
    }
}

Write-Host 'Generated macOS code-signing identity:'
Write-Host "  CN:        $CommonName"
Write-Host "  SHA-1:     $sha1"
Write-Host "  Not after: $notAfterText"
Write-Host "  Output:    $outFull"
Write-Host ''
Write-Host 'Configure GitHub Actions repository secrets (never commit these files):'
Write-Host "  gh secret set MACOS_SIGNING_P12_BASE64 < `"$base64Path`""
Write-Host "  gh secret set MACOS_SIGNING_P12_PASSWORD < `"$passwordPath`""
Write-Host 'If -CommonName differs from the default, also set repository variable MACOS_SIGNING_CERT_CN.'
