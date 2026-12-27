#!/usr/bin/env bash
# @author kongweiguang
# 生成 macOS 长期固定代码签名自签证书（macOS / Linux / Windows Git Bash 均可用，仅依赖 OpenSSL）。
#
# 设计原因与约束：
# - ad-hoc 签名的 designated requirement 绑定单次构建 cdhash，升级后 macOS TCC 授权失效（issue #46）；
#   固定自签证书可把 DR 稳定在「bundle identifier + 证书叶子 SHA-1」，后续版本沿用既有屏幕录制/辅助功能授权；
# - 证书必须在所有构建间长期复用：重复运行只会生成新身份，一旦更换证书，用户仍需重新授权并重新分发安装包；
# - 输出的 P12 base64 与密码仅用于配置 GitHub Actions Secrets，严禁提交到仓库或打印到日志；
# - 默认写入 `./macos-signing/`（已被 .gitignore 忽略），并拒绝覆盖已有证书，除非显式传 `--force`。

set -euo pipefail
umask 077

OUT_DIR="macos-signing"
COMMON_NAME="${MACOS_SIGNING_CERT_CN:-nnDesk Release Signing}"
DAYS="${MACOS_SIGNING_CERT_DAYS:-36500}"
FORCE=0

# 输出命令行参数帮助文本，供 --help 与非法参数报错路径复用。
usage() {
    cat <<'USAGE'
用法: scripts/generate-macos-signing-cert.sh [选项]

选项:
  --out-dir DIR   输出目录（默认 macos-signing，目录权限 700）
  --cn NAME       证书 Common Name（默认 "nnDesk Release Signing"，需与打包导入脚本一致）
  --days N        证书有效天数（默认 36500，约 100 年）
  --force         覆盖已有证书（会更换签名身份，导致旧版本 TCC 授权不再匹配）
  -h, --help      显示本帮助
USAGE
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --out-dir)
            [[ $# -ge 2 && -n "$2" ]] || { echo "--out-dir requires a directory" >&2; exit 1; }
            OUT_DIR="$2"
            shift 2
            ;;
        --cn)
            [[ $# -ge 2 && -n "$2" ]] || { echo "--cn requires a value" >&2; exit 1; }
            COMMON_NAME="$2"
            shift 2
            ;;
        --days)
            [[ $# -ge 2 && -n "$2" ]] || { echo "--days requires a number" >&2; exit 1; }
            DAYS="$2"
            shift 2
            ;;
        --force)
            FORCE=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "unknown argument: $1" >&2
            usage >&2
            exit 1
            ;;
    esac
done

command -v openssl >/dev/null 2>&1 || {
    echo "openssl is required (Linux/macOS preinstalled; Windows install Git for Windows or OpenSSL)" >&2
    exit 1
}
[[ "$COMMON_NAME" =~ ^[A-Za-z0-9._\ ()-]+$ ]] || {
    echo "invalid --cn value; use letters, digits, spaces, '.', '_', '-', '(', ')' only" >&2
    exit 1
}
if [[ ! "$DAYS" =~ ^[0-9]+$ ]] || (( DAYS < 365 )); then
    echo "--days must be an integer >= 365" >&2
    exit 1
fi

KEY="$OUT_DIR/nndesk-macos-signing.key"
CRT="$OUT_DIR/nndesk-macos-signing.crt"
P12="$OUT_DIR/nndesk-macos-signing.p12"
BASE64_OUT="$OUT_DIR/p12-base64.txt"
PASSWORD_OUT="$OUT_DIR/p12-password.txt"
INFO_OUT="$OUT_DIR/cert-info.txt"

if [[ -e "$KEY" || -e "$P12" || -e "$CRT" || -e "$PASSWORD_OUT" ]] && [[ "$FORCE" != "1" ]]; then
    echo "refusing to overwrite existing signing identity in $OUT_DIR (pass --force only if rotating is intended)" >&2
    exit 1
fi

mkdir -p "$OUT_DIR"
chmod 700 "$OUT_DIR"

# 先在输出目录内的隔离暂存目录生成全部产物，全部成功后再逐个原子重命名替换，
# 避免 --force 中途失败（如 OpenSSL 报错或中断）留下新旧混搭的 key/crt/p12/密码。
STAGE_DIR="$(mktemp -d "$OUT_DIR/.staging.XXXXXX")"
chmod 700 "$STAGE_DIR"
trap 'rm -rf "$STAGE_DIR"' EXIT

CONFIG_FILE="$STAGE_DIR/openssl.cnf"
cat > "$CONFIG_FILE" <<EOF
[req]
distinguished_name = dn
x509_extensions = v3_code_sign
prompt = no

[dn]
CN = $COMMON_NAME

[v3_code_sign]
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
subjectKeyIdentifier = hash
EOF

STAGE_KEY="$STAGE_DIR/nndesk-macos-signing.key"
STAGE_CRT="$STAGE_DIR/nndesk-macos-signing.crt"
STAGE_P12="$STAGE_DIR/nndesk-macos-signing.p12"
STAGE_BASE64="$STAGE_DIR/p12-base64.txt"
STAGE_PASSWORD="$STAGE_DIR/p12-password.txt"
STAGE_INFO="$STAGE_DIR/cert-info.txt"

# OpenSSL 与 LibreSSL 生成 RSA 密钥时都会向 stderr 打印 . / + / * 素数筛选进度字符（-quiet 在 LibreSSL 不支持），
# 成功路径把进度日志随暂存目录一并清理保持输出干净；失败时再原样回显 stderr，绝不吞真实报错。
if ! openssl req -x509 -newkey rsa:3072 -sha256 -days "$DAYS" -nodes \
    -config "$CONFIG_FILE" -extensions v3_code_sign \
    -keyout "$STAGE_KEY" -out "$STAGE_CRT" >/dev/null 2>"$STAGE_DIR/keygen.stderr"; then
    cat "$STAGE_DIR/keygen.stderr" >&2
    echo "failed to generate RSA code-signing key and certificate" >&2
    exit 1
fi
chmod 600 "$STAGE_KEY" "$STAGE_CRT"

export P12_PASSWORD
P12_PASSWORD="$(openssl rand -hex 24)"
printf '%s' "$P12_PASSWORD" > "$STAGE_PASSWORD"
chmod 600 "$STAGE_PASSWORD"
# macOS `security import` 不兼容 OpenSSL 3+ 默认的 PBES2/AES-256 + HMAC-SHA256 包，
# 必须使用 macOS Security 框架可解析的 PBE-SHA1-3DES + SHA-1 MAC 组合（与本地验证证书一致）。
openssl pkcs12 -export -inkey "$STAGE_KEY" -in "$STAGE_CRT" -name "$COMMON_NAME" \
    -certpbe PBE-SHA1-3DES -keypbe PBE-SHA1-3DES -macalg sha1 \
    -out "$STAGE_P12" -passout env:P12_PASSWORD >/dev/null
unset P12_PASSWORD
chmod 600 "$STAGE_P12"

# 单行 base64，供 GitHub Actions Secret MACOS_SIGNING_P12_BASE64 直接粘贴或经文件设置。
base64 < "$STAGE_P12" | tr -d '\r\n' > "$STAGE_BASE64"
chmod 600 "$STAGE_BASE64"

CERT_SHA1="$(openssl x509 -in "$STAGE_CRT" -noout -fingerprint -sha1 | sed 's/^.*=//' | tr -d ':' | tr '[:lower:]' '[:upper:]')"
[[ "$CERT_SHA1" =~ ^[0-9A-F]{40}$ ]] || {
    echo "failed to compute certificate SHA-1 fingerprint" >&2
    exit 1
}
NOT_AFTER="$(openssl x509 -in "$STAGE_CRT" -noout -enddate | sed 's/^notAfter=//')"
{
    printf 'COMMON_NAME=%s\n' "$COMMON_NAME"
    printf 'CERT_SHA1=%s\n' "$CERT_SHA1"
    printf 'NOT_AFTER=%s\n' "$NOT_AFTER"
} > "$STAGE_INFO"
chmod 600 "$STAGE_INFO"

mv -f "$STAGE_KEY" "$KEY"
mv -f "$STAGE_CRT" "$CRT"
mv -f "$STAGE_P12" "$P12"
mv -f "$STAGE_PASSWORD" "$PASSWORD_OUT"
mv -f "$STAGE_BASE64" "$BASE64_OUT"
mv -f "$STAGE_INFO" "$INFO_OUT"
rm -rf "$STAGE_DIR"
trap - EXIT

echo "Generated macOS code-signing identity:"
echo "  CN:        $COMMON_NAME"
echo "  SHA-1:     $CERT_SHA1"
echo "  Not after: $NOT_AFTER"
echo "  Output:    $OUT_DIR"
echo
echo "Configure GitHub Actions repository secrets (never commit these files):"
echo "  gh secret set MACOS_SIGNING_P12_BASE64 < \"$BASE64_OUT\""
echo "  gh secret set MACOS_SIGNING_P12_PASSWORD < \"$PASSWORD_OUT\""
echo "If --cn differs from the default, also set repository variable MACOS_SIGNING_CERT_CN to the same value."
