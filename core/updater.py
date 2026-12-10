"""Automatic GitHub Version Checker, MacBook Dynamic Island Update Notifier & 1-Click OTA Upgrader (v3.3.0).

Features:
- Flexible SemVer comparison (`"1.1.1"` vs `"2.1"` -> `True`, `"v3.2.2"` vs `"3.3.0"` -> `True`,
  fullwidth dot `"1。1.1"` normalization, pre-release awareness).
- Non-blocking background check on MCP startup (`0ms` added latency to `initialize`).
- Wakes the MacBook Dynamic Island (`.updateAvailable` violet-cyan aurora card) with 1-click
  silent OTA upgrade (`⚡ 一键无感升级`), release changelog link (`查看更新`), and 12h snooze (`稍后提醒`).
- Cross-platform one-time chat banner + `computer_check_update` MCP tool for macOS, Windows & Linux.
"""

from __future__ import annotations

import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

from core.hud_bridge import HUD

# Source code (plugin.json version + self-upgrade tarball) lives here.
GITHUB_OWNER_REPO = "qixian771-spec/agy-computer-use"
# Prebuilt binaries (.pkg installers, Dynamic Island HUD) are published as GitHub
# Releases here. Change this to GITHUB_OWNER_REPO once releases are published there.
RELEASES_OWNER_REPO = "qixian772/agy-computer-use"
DEFAULT_RELEASE_URL = f"https://github.com/{RELEASES_OWNER_REPO}/releases/latest"
DEFAULT_API_LATEST_URL = f"https://api.github.com/repos/{RELEASES_OWNER_REPO}/releases/latest"
DEFAULT_RAW_MANIFEST_URL = f"https://raw.githubusercontent.com/{GITHUB_OWNER_REPO}/main/plugin.json"
DEFAULT_TARBALL_URL = f"https://codeload.github.com/{GITHUB_OWNER_REPO}/tar.gz/refs/heads/main"

CHECK_TTL_SECONDS = 1800.0       # Re-query GitHub at most once every 30 minutes
SNOOZE_DURATION_SECONDS = 43200.0  # 12 hours when user clicks "稍后提醒"


def normalize_version_string(raw: str) -> str:
    """Clean version text like 'v2.1', 'V1。1.1', 'release-3.3.0' into canonical form."""
    s = str(raw or "").strip().replace("。", ".")
    s = re.sub(r"^[vV]\s*", "", s)
    m = re.search(r"(\d+(?:\.\d+)*(?:-[0-9A-Za-z.-]+)?)", s)
    return m.group(1) if m else ""


def parse_version_key(raw: str) -> Tuple[Tuple[int, ...], int, str]:
    """Parse version string into `(numeric_parts, stability_rank, prerelease_tag)`.

    `stability_rank` is `1` for stable releases and `0` for pre-releases (`-alpha`, `-beta`, `-rc`),
    so `3.3.0` > `3.3.0-beta.1`.
    """
    cleaned = normalize_version_string(raw)
    if not cleaned:
        return ((0,), 0, "")
    if "-" in cleaned:
        num_part, pre_part = cleaned.split("-", 1)
        stability = 0
    else:
        num_part, pre_part = cleaned, ""
        stability = 1

    nums: List[int] = []
    for seg in num_part.split("."):
        if seg.isdigit():
            nums.append(int(seg))
        else:
            digits = re.match(r"^(\d+)", seg)
            nums.append(int(digits.group(1)) if digits else 0)
    return (tuple(nums or [0]), stability, pre_part.lower())


def is_newer_version(current_ver: str, remote_ver: str) -> bool:
    """Return True strictly when `remote_ver` is newer than `current_ver`.

    Examples:
        is_newer_version("1.1.1", "2.1")   -> True   ((2, 1, 0) > (1, 1, 1))
        is_newer_version("2.1", "2.1.0")   -> False  ((2, 1, 0) == (2, 1, 0))
        is_newer_version("3.2.2", "3.3.0") -> True
        is_newer_version("3.3.0", "3.2.9") -> False
    """
    cur_nums, cur_stab, cur_pre = parse_version_key(current_ver)
    rem_nums, rem_stab, rem_pre = parse_version_key(remote_ver)
    if rem_nums == (0,) and not normalize_version_string(remote_ver):
        return False

    max_len = max(len(cur_nums), len(rem_nums), 3)
    cur_padded = cur_nums + (0,) * (max_len - len(cur_nums))
    rem_padded = rem_nums + (0,) * (max_len - len(rem_nums))

    if rem_padded != cur_padded:
        return rem_padded > cur_padded
    if rem_stab != cur_stab:
        return rem_stab > cur_stab
    if rem_pre != cur_pre:
        return rem_pre > cur_pre
    return False


def is_apple_silicon_mac() -> bool:
    if sys.platform != "darwin":
        return False
    if platform.machine() == "arm64":
        return True
    try:
        out = subprocess.check_output(
            ["/usr/sbin/sysctl", "-n", "hw.optional.arm64"],
            stderr=subprocess.DEVNULL,
            timeout=2.0,
            text=True,
        ).strip()
        return out == "1"
    except Exception:
        return False


def get_local_root() -> Path:
    return Path(__file__).resolve().parent.parent


def get_local_version(root: Optional[Path] = None) -> str:
    base = root or get_local_root()
    manifest = base / "plugin.json"
    try:
        if manifest.is_file():
            data = json.loads(manifest.read_text(encoding="utf-8"))
            ver = normalize_version_string(str(data.get("version") or ""))
            if ver:
                return ver
    except Exception:
        pass
    return "3.3.0"


def _resolve_state_file() -> Path:
    plugin_data = os.environ.get("PLUGIN_DATA", "").strip()
    candidates: List[Path] = []
    if plugin_data:
        candidates.append(Path(plugin_data) / "update_check_state.json")
    candidates.append(Path.home() / ".gemini" / "agy-computer-use" / "update_check_state.json")
    uid = os.getuid() if hasattr(os, "getuid") else 0
    candidates.append(Path(f"/tmp/agy_update_state_{uid}.json"))

    for path in candidates:
        try:
            path.parent.mkdir(parents=True, exist_ok=True)
            return path
        except Exception:
            continue
    return candidates[-1]


def _http_get_json(url: str, timeout: float = 3.5) -> Optional[Dict[str, Any]]:
    req = urllib.request.Request(
        url,
        headers={
            "User-Agent": "qixian-computer-use-updater/4.0.0",
            "Accept": "application/vnd.github+json, application/json",
        },
    )
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        if resp.status != 200:
            return None
        raw = resp.read().decode("utf-8", errors="replace")
        data = json.loads(raw)
        return data if isinstance(data, dict) else None


def _extract_first_summary_line(body: str) -> str:
    for raw_line in (body or "").splitlines():
        line = raw_line.strip()
        if not line or line.startswith("```"):
            continue
        line = re.sub(r"^#+\s*", "", line)
        line = re.sub(r"^[-*•]\s*", "", line)
        line = re.sub(r"\*\*([^*]+)\*\*", r"\1", line)
        line = re.sub(r"`([^`]+)`", r"\1", line)
        line = line.strip()
        if len(line) >= 6:
            return line[:76]
    return ""


class AutoUpdater:
    """Thread-safe background update checker & one-click OTA upgrader."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._bg_started = False
        self._banner_emitted = False
        self._hud_notified_ver = ""
        self._latest_result: Optional[Dict[str, Any]] = None

    @property
    def api_latest_url(self) -> str:
        return os.environ.get("AGY_UPDATE_API_URL", DEFAULT_API_LATEST_URL).strip() or DEFAULT_API_LATEST_URL

    @property
    def raw_manifest_url(self) -> str:
        return os.environ.get("AGY_UPDATE_MANIFEST_URL", DEFAULT_RAW_MANIFEST_URL).strip() or DEFAULT_RAW_MANIFEST_URL

    def _read_cache(self) -> Dict[str, Any]:
        st_path = _resolve_state_file()
        try:
            if st_path.is_file():
                data = json.loads(st_path.read_text(encoding="utf-8"))
                if isinstance(data, dict):
                    return data
        except Exception:
            pass
        return {}

    def _write_cache(self, payload: Dict[str, Any]) -> None:
        st_path = _resolve_state_file()
        try:
            st_path.parent.mkdir(parents=True, exist_ok=True)
            tmp = st_path.with_suffix(".json.tmp")
            tmp.write_text(json.dumps(payload, ensure_ascii=False, indent=2), encoding="utf-8")
            os.replace(tmp, st_path)
        except Exception:
            pass

    def _is_snoozed(self, latest_ver: str, cache: Dict[str, Any]) -> bool:
        now = time.time()
        # 1. Check live Dynamic Island HUD state file (written when user clicks "稍后提醒")
        hud_st = HUD.read_state(force=True)
        hud_snooze_ver = normalize_version_string(str(hud_st.get("update_snoozed_ver") or ""))
        hud_snooze_ts = float(hud_st.get("update_snoozed_ts") or 0.0)
        if hud_snooze_ver == latest_ver and (now - hud_snooze_ts) < SNOOZE_DURATION_SECONDS:
            return True

        # 2. Check persistent updater state file
        c_snooze_ver = normalize_version_string(str(cache.get("snoozed_ver") or ""))
        c_snooze_ts = float(cache.get("snoozed_ts") or 0.0)
        if c_snooze_ver == latest_ver and (now - c_snooze_ts) < SNOOZE_DURATION_SECONDS:
            return True
        return False

    def _recommended_installer_url(self) -> str:
        if sys.platform == "darwin":
            pkg = (
                "AGY-Computer-Use-Mac-AppleSilicon.pkg"
                if is_apple_silicon_mac()
                else "AGY-Computer-Use-Mac-Intel.pkg"
            )
            return f"https://github.com/{RELEASES_OWNER_REPO}/releases/latest/download/{pkg}"
        return DEFAULT_RELEASE_URL

    def _fetch_remote_release_info(self, timeout: float = 3.5) -> Dict[str, Any]:
        best_ver = ""
        release_url = DEFAULT_RELEASE_URL
        summary = ""

        # 1. Query GitHub Releases latest API
        try:
            rel = _http_get_json(self.api_latest_url, timeout=timeout)
            if rel:
                tag_ver = normalize_version_string(str(rel.get("tag_name") or rel.get("name") or ""))
                if tag_ver:
                    best_ver = tag_ver
                    release_url = str(rel.get("html_url") or DEFAULT_RELEASE_URL)
                    summary = _extract_first_summary_line(str(rel.get("body") or ""))
        except Exception:
            pass

        # 2. Also query raw plugin.json on main (zero GitHub REST rate-limit & catches untagged bumps)
        try:
            manifest = _http_get_json(self.raw_manifest_url, timeout=timeout)
            if manifest:
                m_ver = normalize_version_string(str(manifest.get("version") or ""))
                if m_ver and (not best_ver or is_newer_version(best_ver, m_ver)):
                    best_ver = m_ver
                    if not summary:
                        summary = str(manifest.get("description") or "")[:76]
        except Exception:
            pass

        return {
            "latest_version": best_ver,
            "release_url": release_url,
            "installer_url": self._recommended_installer_url(),
            "summary": summary,
        }

    def check_for_update(
        self,
        *,
        force: bool = False,
        notify_hud: bool = True,
        current_ver_override: Optional[str] = None,
    ) -> Dict[str, Any]:
        """Check local version against GitHub and optionally pop the MacBook Dynamic Island."""
        if os.environ.get("AGY_DISABLE_UPDATE_CHECK") == "1" and not force:
            cur = normalize_version_string(current_ver_override or get_local_version())
            return {
                "ok": True,
                "checked": False,
                "current_version": cur,
                "latest_version": cur,
                "has_update": False,
            }

        cur_ver = normalize_version_string(current_ver_override or get_local_version()) or "0.0.0"
        cache = self._read_cache()
        now = time.time()

        remote_ver = ""
        release_url = DEFAULT_RELEASE_URL
        installer_url = self._recommended_installer_url()
        summary = ""
        from_cache = False

        if (
            not force
            and cache.get("latest_version")
            and (now - float(cache.get("checked_ts") or 0.0)) < CHECK_TTL_SECONDS
        ):
            remote_ver = normalize_version_string(str(cache.get("latest_version") or ""))
            release_url = str(cache.get("release_url") or DEFAULT_RELEASE_URL)
            installer_url = str(cache.get("installer_url") or installer_url)
            summary = str(cache.get("summary") or "")
            from_cache = True
        else:
            fetched = self._fetch_remote_release_info(timeout=3.5)
            remote_ver = fetched["latest_version"]
            release_url = fetched["release_url"]
            installer_url = fetched["installer_url"]
            summary = fetched["summary"]
            if remote_ver:
                new_cache = dict(cache)
                new_cache.update(
                    {
                        "checked_ts": now,
                        "latest_version": remote_ver,
                        "release_url": release_url,
                        "installer_url": installer_url,
                        "summary": summary,
                    }
                )
                self._write_cache(new_cache)
                cache = new_cache
            elif cache.get("latest_version"):
                remote_ver = normalize_version_string(str(cache.get("latest_version") or ""))
                release_url = str(cache.get("release_url") or DEFAULT_RELEASE_URL)
                summary = str(cache.get("summary") or "")
                from_cache = True

        has_update = bool(remote_ver) and is_newer_version(cur_ver, remote_ver)
        snoozed = self._is_snoozed(remote_ver, cache) if has_update else False

        result: Dict[str, Any] = {
            "ok": bool(remote_ver),
            "checked": True,
            "from_cache": from_cache,
            "current_version": cur_ver,
            "latest_version": remote_ver or cur_ver,
            "has_update": has_update,
            "snoozed": snoozed,
            "release_url": release_url,
            "installer_url": installer_url,
            "summary": summary,
            "upgrade_hint": (
                f"发现新版本 v{remote_ver}（当前 v{cur_ver}）！可在灵动岛点「⚡ 一键无感升级」，"
                f"或对我说「帮我自动升级 computer-use 插件」，或运行: agy plugin install https://github.com/{GITHUB_OWNER_REPO}"
                if has_update
                else f"当前已是最新版本 v{cur_ver}。"
            ),
        }

        with self._lock:
            self._latest_result = result
            should_notify_hud = (
                has_update
                and notify_hud
                and (force or (not snoozed and self._hud_notified_ver != remote_ver))
            )
            if should_notify_hud:
                self._hud_notified_ver = remote_ver

        if should_notify_hud:
            HUD.notify_update(
                current_ver=cur_ver,
                latest_ver=remote_ver,
                release_url=release_url,
                summary=summary or "GitHub 仓库已发布新版本 · 点击下方按钮一键无感升级",
                root_dir=str(get_local_root()),
                py_exe=sys.executable,
            )

        return result

    def start_background_check(self, delay_sec: float = 0.8) -> None:
        with self._lock:
            if self._bg_started:
                return
            self._bg_started = True

        def _worker() -> None:
            if delay_sec > 0:
                time.sleep(delay_sec)
            try:
                self.check_for_update(force=False, notify_hud=True)
            except Exception:
                pass

        t = threading.Thread(target=_worker, name="agy-auto-update-check", daemon=True)
        t.start()

    def pop_session_banner(self) -> str:
        """Return a concise 1-line update prompt at most ONCE per MCP session if an update is pending."""
        with self._lock:
            if self._banner_emitted or not self._latest_result:
                return ""
            res = self._latest_result
            if not res.get("has_update") or res.get("snoozed"):
                return ""
            self._banner_emitted = True
            cur_v = res.get("current_version")
            new_v = res.get("latest_version")
            rel_u = res.get("release_url")
            return (
                f"\n💡 [自动更新提示] 检测到 GitHub 仓库已发布新版本 v{new_v}（当前本地为 v{cur_v}）！"
                f"Mac 顶部灵动岛已弹出「⚡ 一键无感升级」按钮，也可调用 `computer_check_update(auto_upgrade=true)` 直接升级（详情: {rel_u}）。"
            )

    def perform_self_upgrade(self, target_dir: Optional[Path] = None) -> Dict[str, Any]:
        """Download & apply the latest release code + native HUD binary without reinstalling manually."""
        old_ver = get_local_version(target_dir)
        HUD.notify_status("⏳ 正在从 GitHub 拉取最新版本并无感热更新...", phase="open", auto_hide_sec=25.0)

        install_root = target_dir or get_local_root()
        # Check if writable (e.g. ~/.gemini/agy-computer-use or git clone); if read-only plugin cache, try `agy plugin install`
        root_writable = os.access(install_root, os.W_OK)
        agy_cli = shutil.which("agy")
        updated_via_agy_cli = False

        if agy_cli and ("plugins" in str(install_root) or not root_writable):
            try:
                proc = subprocess.run(
                    [agy_cli, "plugin", "install", f"https://github.com/{GITHUB_OWNER_REPO}"],
                    capture_output=True,
                    text=True,
                    timeout=60,
                )
                if proc.returncode == 0:
                    updated_via_agy_cli = True
            except Exception:
                pass

        tarball_url = os.environ.get("AGY_UPDATE_TARBALL_URL", DEFAULT_TARBALL_URL).strip() or DEFAULT_TARBALL_URL
        new_ver = old_ver
        updated_files = 0

        try:
            with tempfile.TemporaryDirectory(prefix="agy_ota_") as tmp_s:
                tmp_dir = Path(tmp_s)
                tar_path = tmp_dir / "repo.tar.gz"

                req = urllib.request.Request(
                    tarball_url,
                    headers={"User-Agent": "qixian-computer-use-updater/4.0.0"},
                )
                with urllib.request.urlopen(req, timeout=20.0) as resp, open(tar_path, "wb") as out_f:
                    shutil.copyfileobj(resp, out_f)

                extract_dir = tmp_dir / "extracted"
                extract_dir.mkdir(parents=True, exist_ok=True)
                with tarfile.open(tar_path, "r:gz") as tf:
                    for member in tf.getmembers():
                        member_path = (extract_dir / member.name).resolve()
                        if not str(member_path).startswith(str(extract_dir.resolve())):
                            raise RuntimeError("Unsafe path inside update archive")
                    tf.extractall(extract_dir)

                subdirs = [d for d in extract_dir.iterdir() if d.is_dir()]
                src_root = subdirs[0] if subdirs else extract_dir
                new_ver = get_local_version(src_root)

                # Determine writable targets to sync (`install_root` if writable, plus `~/.gemini/agy-computer-use` if present)
                sync_targets: List[Path] = []
                if root_writable:
                    sync_targets.append(install_root)
                std_dir = Path.home() / ".gemini" / "agy-computer-use"
                if std_dir.is_dir() and os.access(std_dir, os.W_OK) and std_dir.resolve() not in {
                    p.resolve() for p in sync_targets
                }:
                    sync_targets.append(std_dir)

                sync_items = [
                    "mcp_server.py",
                    "plugin.json",
                    "mcp_config.json",
                    "setup_agy.py",
                    "requirements.txt",
                    "README.md",
                    "LICENSE",
                    "core",
                    "scripts",
                    "skills",
                    "assets",
                    "native",
                ]

                for dest_base in sync_targets:
                    for item_name in sync_items:
                        s_item = src_root / item_name
                        if not s_item.exists():
                            continue
                        if s_item.is_file():
                            d_file = dest_base / item_name
                            d_file.parent.mkdir(parents=True, exist_ok=True)
                            d_file.write_bytes(s_item.read_bytes())
                            if d_file.suffix in (".mjs", ".sh", ".py"):
                                try:
                                    d_file.chmod(0o755)
                                except Exception:
                                    pass
                            updated_files += 1
                        elif s_item.is_dir():
                            for f in s_item.rglob("*"):
                                if f.is_file() and "__pycache__" not in f.parts:
                                    rel = f.relative_to(src_root)
                                    d_file = dest_base / rel
                                    d_file.parent.mkdir(parents=True, exist_ok=True)
                                    d_file.write_bytes(f.read_bytes())
                                    if d_file.suffix in (".mjs", ".sh"):
                                        try:
                                            d_file.chmod(0o755)
                                        except Exception:
                                            pass
                                    updated_files += 1

                # Refresh global skill file if installed
                global_skill = Path.home() / ".gemini" / "skills" / "computer-use" / "SKILL.md"
                src_skill = src_root / "skills" / "computer-use" / "SKILL.md"
                if src_skill.is_file() and global_skill.parent.exists():
                    try:
                        global_skill.write_bytes(src_skill.read_bytes())
                    except Exception:
                        pass

                # On macOS: refresh architecture-pure Dynamic Island binary (`arm64` on M-series, `x86_64` on Intel)
                if sys.platform == "darwin":
                    hud_asset = (
                        "agy-hud-macos-arm64"
                        if is_apple_silicon_mac()
                        else "agy-hud-macos-x86_64"
                    )
                    hud_url = f"https://github.com/{RELEASES_OWNER_REPO}/releases/latest/download/{hud_asset}"
                    tmp_hud = tmp_dir / hud_asset
                    try:
                        req_hud = urllib.request.Request(
                            hud_url,
                            headers={"User-Agent": "qixian-computer-use-updater/4.0.0"},
                        )
                        with urllib.request.urlopen(req_hud, timeout=15.0) as resp_h, open(tmp_hud, "wb") as out_h:
                            shutil.copyfileobj(resp_h, out_h)
                        if tmp_hud.stat().st_size > 50_000:
                            hud_destinations: List[Path] = []
                            for dest_base in sync_targets:
                                hud_destinations.append(dest_base / "bin" / "agy-hud")
                            plugin_data = os.environ.get("PLUGIN_DATA", "").strip()
                            if plugin_data:
                                hud_destinations.append(Path(plugin_data) / "bin" / "agy-hud")

                            for hud_dest in hud_destinations:
                                try:
                                    hud_dest.parent.mkdir(parents=True, exist_ok=True)
                                    staged = hud_dest.with_name(f".agy-hud.new.{os.getpid()}")
                                    staged.write_bytes(tmp_hud.read_bytes())
                                    staged.chmod(0o755)
                                    subprocess.run(
                                        ["codesign", "--force", "--sign", "-", str(staged)],
                                        stdout=subprocess.DEVNULL,
                                        stderr=subprocess.DEVNULL,
                                        timeout=5,
                                    )
                                    # Atomic POSIX rename replaces inode safely even while old agy-hud is running!
                                    os.replace(staged, hud_dest)
                                except Exception:
                                    pass
                    except Exception:
                        pass

            # Update cached version state so it doesn't re-prompt for the version we just installed
            self._write_cache(
                {
                    "checked_ts": time.time(),
                    "latest_version": new_ver,
                    "release_url": DEFAULT_RELEASE_URL,
                    "installer_url": self._recommended_installer_url(),
                    "summary": "",
                }
            )
            HUD.notify_status(
                f"✓ 已自动升级到 v{new_ver}！新会话即刻生效",
                done=True,
                phase="done",
                auto_hide_sec=4.0,
            )
            return {
                "ok": True,
                "previous_version": old_ver,
                "upgraded_version": new_ver,
                "updated_files": updated_files,
                "updated_via_agy_cli": updated_via_agy_cli,
                "message": f"已成功从 v{old_ver} 自动无感升级至 v{new_ver}！重启或新开一个会话即可加载新版引擎。",
            }
        except Exception as exc:
            HUD.notify_status(
                f"自动拉取受阻，已为你打开新版本下载页",
                done=False,
                phase="auth",
                auto_hide_sec=4.0,
            )
            return {
                "ok": updated_via_agy_cli,
                "previous_version": old_ver,
                "upgraded_version": new_ver,
                "updated_via_agy_cli": updated_via_agy_cli,
                "error": str(exc),
                "release_url": DEFAULT_RELEASE_URL,
                "installer_url": self._recommended_installer_url(),
            }


UPDATER = AutoUpdater()


def _cli_main() -> int:
    """Allow native MacBook Dynamic Island button `⚡ 一键无感升级` to invoke OTA upgrade directly."""
    import argparse

    parser = argparse.ArgumentParser(description="AGY Computer Use Auto-Updater")
    parser.add_argument("--self-upgrade", action="store_true", help="Download and apply latest update in-place")
    parser.add_argument("--target-dir", type=str, default="", help="Target installation directory")
    parser.add_argument("--check", action="store_true", help="Force check GitHub for updates")
    args = parser.parse_args()

    if args.self_upgrade:
        t_dir = Path(args.target_dir).expanduser().resolve() if args.target_dir else None
        res = UPDATER.perform_self_upgrade(target_dir=t_dir)
        sys.stderr.write(json.dumps(res, ensure_ascii=False) + "\n")
        return 0 if res.get("ok") else 1

    res = UPDATER.check_for_update(force=True, notify_hud=True)
    sys.stdout.write(json.dumps(res, ensure_ascii=False, indent=2) + "\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(_cli_main())
