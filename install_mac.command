#!/usr/bin/env bash
set -euo pipefail

export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
SRC_DIR="$(cd "$(dirname "$0")" && pwd)"
INSTALL_DIR="$HOME/.gemini/agy-computer-use"
INSTALLED_BIN="$INSTALL_DIR/bin/agy-computer-use"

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

# 清除隔离属性并执行本地 Ad-Hoc 签名，保证 macOS 权限授权稳定
xattr -cr "$BUILD_BIN" 2>/dev/null || true
codesign --force --sign - "$BUILD_BIN" 2>/dev/null || true

# 4. 运行纯 Rust 内置安装器（部署单二进制 + 全局 Skill + MCP 配置，零 Python）
echo "📦 正在安装单二进制并配置 Antigravity MCP 与全局 Skill..."
"$BUILD_BIN" install "$@"

if [ -x "$INSTALLED_BIN" ]; then
  xattr -cr "$INSTALLED_BIN" 2>/dev/null || true
  codesign --force --sign - "$INSTALLED_BIN" 2>/dev/null || true
  # 5. 启动内置 MacBook 灵动岛演示
  nohup "$INSTALLED_BIN" hud --demo >/dev/null 2>&1 </dev/null &
fi

echo ""
echo "======================================================================"
echo "  ✅ AGY Computer Use v5.0 (纯 Rust 单二进制 + 10路并行) 已安装完成！"
echo "  • 单一可执行文件: $INSTALLED_BIN（ZERO Python / ZERO Swift）"
echo "  • 进程内 ScreenCaptureKit 热抓帧 <5ms + 0.2ms 变化门控跳过"
echo "  • 原生 AXUIElement + Apple Neural Engine Vision OCR 混合直控"
echo "  • Tokio 16路并发 MCP + 10路并行泳道 + 0.0% 待机 CPU 灵动岛"
echo "  • 请在 Antigravity -> MCP Servers 点一次 Refresh（或重开会话）激活！"
echo "======================================================================"
