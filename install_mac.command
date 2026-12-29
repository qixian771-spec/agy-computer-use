#!/usr/bin/env bash
set -euo pipefail

export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
SRC_DIR="$(cd "$(dirname "$0")" && pwd)"
INSTALL_DIR="$HOME/.gemini/agy-computer-use"
APP_BUNDLE="$INSTALL_DIR/AGYComputerUse.app"
INSTALLED_BIN="$APP_BUNDLE/Contents/MacOS/agy-computer-use"

echo "======================================================================"
echo "  ⚡ AGY Computer Use v5.0 — 纯 Rust 单二进制毫秒内核一键构建安装"
echo "======================================================================"

# 1. 停止旧版 HUD / 原生守护进程
pkill -f "console_server.py" 2>/dev/null || true
pkill -f "agy-hud" 2>/dev/null || true
pkill -f "agy-native" 2>/dev/null || true
pkill -f "agy-computer-use hud" 2>/dev/null || true

# 2. 检查 Rust 工具链（零 Python / 零 Swift 依赖）
if ! command -v cargo >/dev/null 2>&1; then
  echo "❌ 未检测到 Rust/Cargo 工具链！"
  echo "请先安装 Rustup："
  echo "  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh"
  exit 1
fi

cd "$SRC_DIR"

# 3. 编译单二进制 Release 版本（静态链接 macOS Objective-C PAL + ScreenCaptureKit + Vision + HUD）
echo "🦀 正在编译 agy-computer-use v5.0 Release 单二进制..."
cargo build --release

BUILD_BIN="$SRC_DIR/target/release/agy-computer-use"
if [ ! -x "$BUILD_BIN" ]; then
  echo "❌ 编译产物未找到: $BUILD_BIN"
  exit 1
fi

# 4. 运行纯 Rust 内置安装器（打包 AGYComputerUse.app + 固定 Bundle ID 签名 + MCP 配置 + Skill）
# 传 --skip-doctor 避免未签名构建目录触发多余权限弹窗；统一仅从已签名的 AGYComputerUse.app 启动！
echo "📦 正在打包 AGYComputerUse.app 并配置 Antigravity MCP 与全局 Skill..."
"$BUILD_BIN" install --skip-doctor

if [ -x "$INSTALLED_BIN" ]; then
  # 如未显式传入 --skip-doctor，仅从单一签名 App Bundle 执行一次体检
  SKIP_DOC=0
  for arg in "$@"; do
    if [ "$arg" = "--skip-doctor" ]; then
      SKIP_DOC=1
    fi
  done
  if [ "$SKIP_DOC" -eq 0 ]; then
    "$INSTALLED_BIN" doctor || true
  fi
  # 5. 启动内置 MacBook 灵动岛演示
  nohup "$INSTALLED_BIN" hud --demo >/dev/null 2>&1 </dev/null &
fi

echo ""
echo "======================================================================"
echo "  ✅ AGY Computer Use v5.0 (纯 Rust 单二进制 + App Bundle) 已安装完成！"
echo "  • App Bundle : $APP_BUNDLE (Bundle ID: com.agy.computer-use)"
echo "  • 进程内 ScreenCaptureKit 热抓帧 <5ms + 0.2ms 变化门控跳过"
echo "  • 原生 AXUIElement + Apple Vision OCR + 防输入法干扰原子粘贴"
echo "  • 支持 DaVinci Resolve / 微信 / 系统弹窗枚举 + 焦点切换防卡死告警"
echo "  • 请在 Antigravity -> MCP Servers 点一次 Refresh（或重开会话）激活！"
echo "======================================================================"
