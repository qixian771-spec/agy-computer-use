#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"
VERSION="$(python3 -c "import json; print(json.load(open('plugin.json'))['version'])")"

WORK="${RUNNER_TEMP:-/tmp}/macbuild"
rm -rf "$WORK"

STAGE_DIR="$WORK/root/Library/Application Support/AGYComputerUse"
mkdir -p "$STAGE_DIR/app"
mkdir -p "$STAGE_DIR/bin"
mkdir -p "$WORK/raw_py"
mkdir -p "$WORK/scripts"
mkdir -p "$WORK/out"

echo "==> [1/5] Compiling Intel (x86_64 macOS 11.0+) + Apple Silicon (arm64 macOS 12.0+) Swift Dynamic Island HUD..."
swiftc -O -target arm64-apple-macos12.0 \
  native/macos/agy_hud.swift \
  -o "$WORK/agy-hud-arm64" \
  -framework AppKit -framework QuartzCore -framework CoreGraphics

swiftc -O -target x86_64-apple-macos11.0 \
  native/macos/agy_hud.swift \
  -o "$WORK/agy-hud-x86_64" \
  -framework AppKit -framework QuartzCore -framework CoreGraphics

lipo -create "$WORK/agy-hud-arm64" "$WORK/agy-hud-x86_64" -output "$WORK/out/agy-hud-macos-universal"
cp -f "$WORK/agy-hud-arm64" "$WORK/out/agy-hud-macos-arm64"
cp -f "$WORK/agy-hud-x86_64" "$WORK/out/agy-hud-macos-x86_64"

for BIN in "$WORK/out/agy-hud-macos-universal" "$WORK/out/agy-hud-macos-arm64" "$WORK/out/agy-hud-macos-x86_64"; do
  chmod 755 "$BIN"
  codesign --force --sign - "$BIN"
  file "$BIN"
done

echo "==> [2/5] Copying clean MCP engine payload..."
rsync -a \
  --exclude='.git' \
  --exclude='.github' \
  --exclude='.venv' \
  --exclude='tests' \
  --exclude='ui' \
  --exclude='__pycache__' \
  --exclude='*.pyc' \
  ./ "$STAGE_DIR/app/"

echo "==> [3/5] Preparing self-contained Python 3.11 runtimes (Intel x86_64 + Apple Silicon arm64)..."
uv python install --install-dir "$WORK/uv_arm64" --no-bin cpython-3.11-macos-aarch64-none
PY_ARM64_SRC="$(find "$WORK/uv_arm64" -mindepth 1 -maxdepth 1 -type d -name "cpython-*" | head -n 1)"
rsync -a "$PY_ARM64_SRC/" "$WORK/raw_py/py_arm64/"

PY_ARM64_BIN="$WORK/raw_py/py_arm64/bin/python3"
PY_ARM64_SITE="$("$PY_ARM64_BIN" -c 'import sysconfig; print(sysconfig.get_path("purelib"))')"

uv pip install \
  --python "$PY_ARM64_BIN" \
  --target "$PY_ARM64_SITE" \
  --python-platform aarch64-apple-darwin \
  -r requirements.txt

"$PY_ARM64_BIN" -c "import platform, mss, PIL, pyautogui, pyperclip, requests; assert platform.machine()=='arm64'; print('  Verified Apple Silicon arm64 runtime OK!')"

uv python install --install-dir "$WORK/uv_x86_64" --no-bin cpython-3.11-macos-x86_64-none
PY_X64_SRC="$(find "$WORK/uv_x86_64" -mindepth 1 -maxdepth 1 -type d -name "cpython-*" | head -n 1)"
rsync -a "$PY_X64_SRC/" "$WORK/raw_py/py_x86_64/"

PY_X64_SITE="$(find "$WORK/raw_py/py_x86_64/lib" -maxdepth 3 -name "site-packages" -type d | head -n 1)"
uv pip install \
  --python "$PY_ARM64_BIN" \
  --target "$PY_X64_SITE" \
  --python-platform x86_64-apple-darwin \
  -r requirements.txt

file "$WORK/raw_py/py_x86_64/bin/python3.11"

for PYROOT in "$WORK/raw_py/py_arm64" "$WORK/raw_py/py_x86_64"; do
  rm -rf \
    "$PYROOT/lib/python3.11/test" \
    "$PYROOT/lib/python3.11/idlelib" \
    "$PYROOT/lib/python3.11/tkinter" \
    "$PYROOT/lib/python3.11/turtledemo" \
    "$PYROOT/lib/python3.11/ensurepip" \
    "$PYROOT/lib/python3.11/config-"*
  find "$PYROOT" -name "PyObjCTest" -type d -prune -exec rm -rf {} + 2>/dev/null || true
  find "$PYROOT" -name "*.dSYM" -type d -prune -exec rm -rf {} + 2>/dev/null || true
  find "$PYROOT" -name "__pycache__" -type d -prune -exec rm -rf {} + 2>/dev/null || true
  find "$PYROOT" -name "*.a" -type f -delete 2>/dev/null || true
  find "$PYROOT" -type f \( -name "*.dylib" -o -name "*.so" -o -perm -u+x \) -exec codesign --force --sign - {} \; 2>/dev/null || true
done

# CRITICAL FIX FOR INTEL MACS:
# Archive py_arm64 and py_x86_64 into .tar.gz before pkgbuild!
# Leaving raw arm64-only Mach-O binaries unpacked inside --root causes Apple's pkgbuild
# on an arm64 runner to stamp PackageInfo with arm64-only, triggering "不支持基于 Intel 的 Mac"!
tar -czf "$WORK/py_arm64.tar.gz" -C "$WORK/raw_py/py_arm64" .
tar -czf "$WORK/py_x86_64.tar.gz" -C "$WORK/raw_py/py_x86_64" .

echo "==> [4/5] Writing postinstall & installer UI..."
cat > "$WORK/scripts/postinstall" <<'POST'
#!/bin/bash
export PATH="/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
CONSOLE_USER="$(stat -f "%Su" /dev/console)"
if [ -z "$CONSOLE_USER" ] || [ "$CONSOLE_USER" = "root" ]; then
  exit 0
fi
USER_HOME="$(dscl . -read "/Users/$CONSOLE_USER" NFSHomeDirectory | awk '{print $2}')"
STAGE="/Library/Application Support/AGYComputerUse"

pkill -f "console_server.py" 2>/dev/null || true
pkill -f "agy-hud" 2>/dev/null || true
rm -rf "/Applications/AGY Computer Use.app" \
       "$USER_HOME/Desktop/AGY Computer Use.app" \
       "$USER_HOME/Desktop/AGY 静默操控台.command" 2>/dev/null || true

xattr -cr "$STAGE" 2>/dev/null || true

if [ "$(/usr/sbin/sysctl -n hw.optional.arm64 2>/dev/null || echo 0)" = "1" ] && [ -f "$STAGE/py_arm64.tar.gz" ]; then
  PY_TAR="$STAGE/py_arm64.tar.gz"
  ARCH_PREFIX="/usr/bin/arch -arm64"
elif [ -f "$STAGE/py_x86_64.tar.gz" ]; then
  PY_TAR="$STAGE/py_x86_64.tar.gz"
  ARCH_PREFIX=""
else
  PY_TAR="$STAGE/py_arm64.tar.gz"
  ARCH_PREFIX=""
fi

sudo -u "$CONSOLE_USER" -H bash -c "
  INSTALL_DIR=\"\$HOME/.gemini/agy-computer-use\"
  rm -rf \"\$INSTALL_DIR/runtime\"
  mkdir -p \"\$INSTALL_DIR/bin\" \"\$INSTALL_DIR/runtime\"
  rsync -a --delete --exclude='bin' --exclude='runtime' --exclude='.venv' '$STAGE/app/' \"\$INSTALL_DIR/\"
  cp -f '$STAGE/bin/agy-hud' \"\$INSTALL_DIR/bin/agy-hud\"
  chmod 755 \"\$INSTALL_DIR/bin/agy-hud\"
  tar -xzf '$PY_TAR' -C \"\$INSTALL_DIR/runtime\"
  xattr -cr \"\$INSTALL_DIR\" 2>/dev/null || true
  $ARCH_PREFIX \"\$INSTALL_DIR/runtime/bin/python3\" \"\$INSTALL_DIR/setup_agy.py\" --python-exe \"\$INSTALL_DIR/runtime/bin/python3\" --skip-doctor
  nohup $ARCH_PREFIX \"\$INSTALL_DIR/bin/agy-hud\" --demo >/dev/null 2>&1 </dev/null &
" || true

rm -rf "$STAGE" 2>/dev/null || true
exit 0
POST
chmod 755 "$WORK/scripts/postinstall"

cat > "$WORK/welcome.html" <<WELCOME
<!DOCTYPE html><html><body style="font-family:-apple-system,BlinkMacSystemFont,sans-serif;padding:12px;">
<h2>⚡ Dynamic Island Computer Use v${VERSION}（支持 Intel + Apple 芯片全系列 Mac）</h2>
<p>点击<b>「继续」</b>即可一键安装顶部悬浮灵动岛（Intel Mac 自动适配顶部悬浮灵动岛，刘海屏 Mac 自动融合刘海）：</p>
<ul>
  <li><b>完美兼容 Intel (x86_64) 与 Apple Silicon (M系列)</b>：平时 100% 隐形（0% CPU），直接集成进本地 Antigravity 对话框；</li>
  <li><b>60fps 弹性物理动画 + 律动声波</b>：AI 后台干活时从屏幕顶部丝滑伸展，实时显示正在干嘛，鼠标悬停自动展开快捷抽屉；</li>
  <li><b>扫码 / 登录 / 验证 / 系统权限全接管</b>：遇到登录或验证时泛起琥珀流光弹出窗口，扫码完成自动缩回后台继续执行！</li>
</ul>
</body></html>
WELCOME

echo "==> [5/5] Building 3 macOS Installers: Universal + Dedicated Intel (x86_64) + Dedicated Apple Silicon (arm64)..."

build_pkg_variant() {
  local IDENT="$1"
  local TITLE="$2"
  local HOST_ARCHS="$3"
  local OUT_PKG="$4"

  pkgbuild \
    --root "$WORK/root" \
    --scripts "$WORK/scripts" \
    --identifier "$IDENT" \
    --version "${VERSION}" \
    --install-location "/" \
    "$WORK/comp-$IDENT.pkg"

  cat > "$WORK/dist-$IDENT.xml" <<DIST
<?xml version="1.0" encoding="utf-8"?>
<installer-gui-script minSpecVersion="2">
  <title>$TITLE</title>
  <welcome file="welcome.html" mime-type="text/html"/>
  <options customize="never" require-scripts="true" hostArchitectures="$HOST_ARCHS"/>
  <choices-outline>
    <line choice="default">
      <line choice="$IDENT"/>
    </line>
  </choices-outline>
  <choice id="default"/>
  <choice id="$IDENT" visible="false">
    <pkg-ref id="$IDENT"/>
  </choice>
  <pkg-ref id="$IDENT" version="${VERSION}" onConclusion="none">comp-$IDENT.pkg</pkg-ref>
</installer-gui-script>
DIST

  productbuild \
    --distribution "$WORK/dist-$IDENT.xml" \
    --resources "$WORK" \
    --package-path "$WORK" \
    "$OUT_PKG"
}

# Variant A: Universal (Intel x86_64 + Apple Silicon arm64 — ZERO raw arm64-only Mach-O in --root!)
rm -f "$STAGE_DIR"/py_*.tar.gz
cp -f "$WORK/py_x86_64.tar.gz" "$STAGE_DIR/py_x86_64.tar.gz"
cp -f "$WORK/py_arm64.tar.gz" "$STAGE_DIR/py_arm64.tar.gz"
cp -f "$WORK/out/agy-hud-macos-universal" "$STAGE_DIR/bin/agy-hud"
build_pkg_variant \
  "com.qixian.agy-computer-use.pkg" \
  "Dynamic Island Computer Use v${VERSION} (Intel + Apple 芯片通用版)" \
  "x86_64,arm64" \
  "$WORK/out/AGY-Computer-Use-Mac-Installer.pkg"

# Variant B: 100% Pure Intel Mac (x86_64 ONLY — ~half size, guaranteed 0 arm64 bytes!)
rm -f "$STAGE_DIR"/py_*.tar.gz
cp -f "$WORK/py_x86_64.tar.gz" "$STAGE_DIR/py_x86_64.tar.gz"
cp -f "$WORK/out/agy-hud-macos-x86_64" "$STAGE_DIR/bin/agy-hud"
build_pkg_variant \
  "com.qixian.agy-computer-use.intel.pkg" \
  "Dynamic Island Computer Use v${VERSION} (Intel 芯片 Mac 专属版)" \
  "x86_64" \
  "$WORK/out/AGY-Computer-Use-Mac-Intel.pkg"

# Variant C: 100% Pure Apple Silicon Mac (arm64 ONLY — ~half size!)
rm -f "$STAGE_DIR"/py_*.tar.gz
cp -f "$WORK/py_arm64.tar.gz" "$STAGE_DIR/py_arm64.tar.gz"
cp -f "$WORK/out/agy-hud-macos-arm64" "$STAGE_DIR/bin/agy-hud"
build_pkg_variant \
  "com.qixian.agy-computer-use.arm64.pkg" \
  "Dynamic Island Computer Use v${VERSION} (Apple Silicon M芯片专属版)" \
  "arm64" \
  "$WORK/out/AGY-Computer-Use-Mac-AppleSilicon.pkg"

# Verify Intel PKG Distribution & PackageInfo have x86_64 and NO arm64 requirement!
rm -rf "$WORK/verify_intel" "$WORK/verify_univ"
pkgutil --expand "$WORK/out/AGY-Computer-Use-Mac-Intel.pkg" "$WORK/verify_intel"
cat "$WORK/verify_intel/Distribution"
cat "$WORK/verify_intel"/*.pkg/PackageInfo
if grep -q "arm64" "$WORK/verify_intel/Distribution" "$WORK/verify_intel"/*.pkg/PackageInfo; then
  echo "FATAL: Intel PKG unexpectedly contains arm64 requirement!"
  exit 1
fi

pkgutil --expand "$WORK/out/AGY-Computer-Use-Mac-Installer.pkg" "$WORK/verify_univ"
cat "$WORK/verify_univ/Distribution"
cat "$WORK/verify_univ"/*.pkg/PackageInfo

ls -lh "$WORK/out/"
echo "✅ v${VERSION} Intel (.pkg) + Universal (.pkg) + Apple Silicon (.pkg) built and verified!"
