#!/usr/bin/env node
/**
 * Cross-platform stdio MCP launcher for the Antigravity Plugin runtime.
 *
 * Why this exists:
 * - Installed Antigravity plugins unpack into a read-only `${PLUGIN_ROOT}` and receive
 *   a persistent writable `${PLUGIN_DATA}` directory.
 * - Buffers initial MCP JSON-RPC stdin frames while verifying/bootstrapping Python 3
 *   dependencies inside `${PLUGIN_DATA}/venv` (logs strictly to stderr, never stdout).
 * - On macOS, asynchronously stages the Universal 2 MacBook Dynamic Island HUD binary
 *   (`${PLUGIN_DATA}/bin/agy-hud`) in the background so `initialize` responds immediately.
 */

import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import https from "node:https";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);

const PLUGIN_ROOT = process.env.PLUGIN_ROOT || path.resolve(__dirname, "..");
const PLUGIN_DATA =
  process.env.PLUGIN_DATA ||
  path.join(os.homedir(), ".gemini", "agy-computer-use", "plugin-data");

const IS_WIN = process.platform === "win32";
const IS_MAC = process.platform === "darwin";
const DEPS_STAMP = ".agy_deps_v4_0_ok"; // bumped: v4 adds the `mcp` SDK
// Prebuilt HUD binaries are attached to this repo's GitHub Releases (built by .github/workflows on v* tags).
const RELEASE_HUD_URLS_ARM64 = [
  "https://github.com/qixian771-spec/agy-computer-use/releases/latest/download/agy-hud-macos-arm64",
  "https://github.com/qixian771-spec/agy-computer-use/releases/latest/download/agy-hud-macos-universal",
];
const RELEASE_HUD_URLS_INTEL = [
  "https://github.com/qixian771-spec/agy-computer-use/releases/latest/download/agy-hud-macos-x86_64",
  "https://github.com/qixian771-spec/agy-computer-use/releases/latest/download/agy-hud-macos-universal",
];

// Buffer incoming MCP JSON-RPC frames during cold-start bootstrap so nothing is dropped.
const stdinChunks = [];
let childStdin = null;

process.stdin.on("data", (chunk) => {
  if (childStdin) {
    childStdin.write(chunk);
  } else {
    stdinChunks.push(chunk);
  }
});

process.stdin.on("end", () => {
  if (childStdin) {
    childStdin.end();
  }
});

function logErr(msg) {
  process.stderr.write(`[qixian-computer-use] ${msg}\n`);
}

function venvPythonPath(venvDir) {
  return IS_WIN
    ? path.join(venvDir, "Scripts", "python.exe")
    : path.join(venvDir, "bin", "python3");
}

function isAppleSiliconHardware() {
  if (!IS_MAC) return false;
  if (process.arch === "arm64") return true;
  // Immune to Rosetta 2: returns "1" on M1/M2/M3/M4 even inside an x86_64 process!
  const res = spawnSync("/usr/sbin/sysctl", ["-n", "hw.optional.arm64"], {
    encoding: "utf-8",
    timeout: 2000,
  });
  return res.status === 0 && res.stdout.trim() === "1";
}

const IS_APPLE_SILICON = isAppleSiliconHardware();

function spawnPySync(pyCmd, prefixArgs, pyArgs, opts = {}) {
  if (IS_APPLE_SILICON) {
    return spawnSync("/usr/bin/arch", ["-arm64", pyCmd, ...prefixArgs, ...pyArgs], opts);
  }
  return spawnSync(pyCmd, [...prefixArgs, ...pyArgs], opts);
}

function hasRequiredPackages(pyBin) {
  if (!pyBin || !fs.existsSync(pyBin)) return false;
  const check = spawnPySync(
    pyBin,
    [],
    [
      "-c",
      IS_APPLE_SILICON
        ? "import platform, mcp, mss, PIL, pyautogui, pyperclip, requests; assert platform.machine() == 'arm64'"
        : "import mcp, mss, PIL, pyautogui, pyperclip, requests",
    ],
    { stdio: "ignore", timeout: 8000 }
  );
  return check.status === 0;
}

function findBasePython3() {
  const candidates = IS_WIN
    ? [
        ["python", []],
        ["py", ["-3"]],
        [
          path.join(
            process.env.LOCALAPPDATA || "",
            "Programs",
            "Python",
            "Python312",
            "python.exe"
          ),
          [],
        ],
        [
          path.join(
            process.env.LOCALAPPDATA || "",
            "Programs",
            "Python",
            "Python311",
            "python.exe"
          ),
          [],
        ],
      ]
    : IS_APPLE_SILICON
      ? [
          ["/opt/homebrew/bin/python3", []],
          [
            "/Library/Frameworks/Python.framework/Versions/Current/bin/python3",
            [],
          ],
          ["/usr/bin/python3", []],
          ["python3", []],
          ["/usr/local/bin/python3", []],
        ]
      : [
          ["/opt/homebrew/bin/python3", []],
          ["/usr/local/bin/python3", []],
          [
            "/Library/Frameworks/Python.framework/Versions/Current/bin/python3",
            [],
          ],
          ["python3", []],
          ["/usr/bin/python3", []],
          ["python", []],
        ];

  const augmentedPath = IS_WIN
    ? process.env.PATH || ""
    : `/opt/homebrew/bin:/usr/local/bin:${process.env.PATH || "/usr/bin:/bin"}`;

  for (const [cmd, prefixArgs] of candidates) {
    if (!cmd) continue;
    const res = spawnPySync(
      cmd,
      prefixArgs,
      [
        "-c",
        IS_APPLE_SILICON
          ? "import platform, sys; raise SystemExit(0 if sys.version_info >= (3, 10) and platform.machine() == 'arm64' else 1)"
          : "import sys; raise SystemExit(0 if sys.version_info >= (3, 10) else 1)",
      ],
      {
        stdio: "ignore",
        timeout: 5000,
        env: { ...process.env, PATH: augmentedPath },
      }
    );
    if (res.status === 0) {
      return { cmd, prefixArgs, augmentedPath };
    }
  }
  return null;
}

function resolveOrBootstrapPython() {
  const pluginVenvDir = path.join(PLUGIN_DATA, "venv");
  const pluginVenvPy = venvPythonPath(pluginVenvDir);
  const stampFile = path.join(pluginVenvDir, DEPS_STAMP);

  // 1. Fast path: already bootstrapped inside ${PLUGIN_DATA}/venv (verify arm64 on Apple Silicon)
  if (fs.existsSync(pluginVenvPy) && fs.existsSync(stampFile)) {
    if (!IS_APPLE_SILICON || hasRequiredPackages(pluginVenvPy)) {
      return pluginVenvPy;
    }
    fs.rmSync(pluginVenvDir, { recursive: true, force: true });
  }

  // 2. Fast path: reuse standalone ~/.gemini/agy-computer-use/runtime or repo .venv if healthy
  const standaloneRuntimePy = venvPythonPath(
    path.join(os.homedir(), ".gemini", "agy-computer-use", "runtime")
  );
  if (hasRequiredPackages(standaloneRuntimePy)) {
    return standaloneRuntimePy;
  }

  const localDevPy = venvPythonPath(path.join(PLUGIN_ROOT, ".venv"));
  if (hasRequiredPackages(localDevPy)) {
    return localDevPy;
  }

  // 3. Cold-start self-bootstrap into writable ${PLUGIN_DATA}/venv
  fs.mkdirSync(PLUGIN_DATA, { recursive: true });
  const basePy = findBasePython3();
  if (!basePy) {
    logErr(
      "ERROR: Python 3.10+ was not found on this machine. Please install Python 3 (https://www.python.org/downloads/)."
    );
    process.exit(1);
  }

  if (!fs.existsSync(pluginVenvPy)) {
    logErr(`Creating isolated Python runtime in ${pluginVenvDir} ...`);
    const mk = spawnPySync(
      basePy.cmd,
      basePy.prefixArgs,
      ["-m", "venv", pluginVenvDir],
      {
        stdio: ["ignore", process.stderr, process.stderr],
        env: { ...process.env, PATH: basePy.augmentedPath },
      }
    );
    if (mk.status !== 0) {
      logErr("ERROR: Failed to create Python virtual environment.");
      process.exit(1);
    }
  }

  const reqFile = path.join(PLUGIN_ROOT, "requirements.txt");
  logErr("Installing Python dependencies into PLUGIN_DATA ...");
  const pip = spawnPySync(
    pluginVenvPy,
    [],
    [
      "-m",
      "pip",
      "install",
      "--quiet",
      "--disable-pip-version-check",
      "-r",
      reqFile,
    ],
    {
      stdio: ["ignore", process.stderr, process.stderr],
      env: { ...process.env, PATH: basePy.augmentedPath },
    }
  );
  if (pip.status !== 0) {
    logErr("ERROR: pip install failed.");
    process.exit(1);
  }

  fs.writeFileSync(stampFile, `${new Date().toISOString()}\n`, "utf-8");
  return pluginVenvPy;
}

function downloadFileFollowRedirects(url, destPath, redirectsLeft = 5) {
  return new Promise((resolve, reject) => {
    if (redirectsLeft <= 0) {
      reject(new Error("Too many redirects"));
      return;
    }
    const req = https.get(
      url,
      { headers: { "User-Agent": "qixian-computer-use/4.0.0" }, timeout: 12000 },
      (res) => {
        if (
          res.statusCode &&
          res.statusCode >= 300 &&
          res.statusCode < 400 &&
          res.headers.location
        ) {
          res.resume();
          const nextUrl = new URL(res.headers.location, url).toString();
          downloadFileFollowRedirects(nextUrl, destPath, redirectsLeft - 1).then(
            resolve,
            reject
          );
          return;
        }
        if (res.statusCode !== 200) {
          res.resume();
          reject(new Error(`HTTP ${res.statusCode}`));
          return;
        }
        const file = fs.createWriteStream(destPath, { mode: 0o755 });
        res.pipe(file);
        file.on("finish", () => file.close(() => resolve(true)));
        file.on("error", (err) => {
          fs.rmSync(destPath, { force: true });
          reject(err);
        });
      }
    );
    req.on("timeout", () => {
      req.destroy(new Error("Request timeout"));
    });
    req.on("error", reject);
  });
}

async function ensureMacHudBinaryAsync(targetHudBin) {
  if (!IS_MAC) return;
  try {
    let manifestVer = "4.0.0";
    try {
      const m = JSON.parse(
        fs.readFileSync(path.join(PLUGIN_ROOT, "plugin.json"), "utf-8")
      );
      if (m && m.version) manifestVer = String(m.version);
    } catch {}
    const verStampFile = `${targetHudBin}.version`;
    const currentStamp = fs.existsSync(verStampFile)
      ? fs.readFileSync(verStampFile, "utf-8").trim()
      : "";
    if (fs.existsSync(targetHudBin) && currentStamp === manifestVer) return;

    const legacyHud = path.join(
      os.homedir(),
      ".gemini",
      "agy-computer-use",
      "bin",
      "agy-hud"
    );
    const bundledHud = path.join(PLUGIN_ROOT, "bin", "agy-hud");
    fs.mkdirSync(path.dirname(targetHudBin), { recursive: true });

    if (fs.existsSync(bundledHud)) {
      fs.copyFileSync(bundledHud, targetHudBin);
      fs.chmodSync(targetHudBin, 0o755);
      fs.writeFileSync(verStampFile, `${manifestVer}\n`, "utf-8");
      return;
    }
    if (!fs.existsSync(targetHudBin) && fs.existsSync(legacyHud)) {
      fs.copyFileSync(legacyHud, targetHudBin);
      fs.chmodSync(targetHudBin, 0o755);
      fs.writeFileSync(verStampFile, `${manifestVer}\n`, "utf-8");
      return;
    }

    const tmpBin = `${targetHudBin}.tmp.${process.pid}`;
    let downloaded = false;
    const urls = IS_APPLE_SILICON ? RELEASE_HUD_URLS_ARM64 : RELEASE_HUD_URLS_INTEL;
    for (const url of urls) {
      try {
        await downloadFileFollowRedirects(url, tmpBin);
        const stat = fs.statSync(tmpBin);
        if (stat.size > 50_000) {
          downloaded = true;
          break;
        }
      } catch {
        fs.rmSync(tmpBin, { force: true });
      }
    }

    if (!downloaded) {
      const swiftSrc = path.join(PLUGIN_ROOT, "native", "macos", "agy_hud.swift");
      if (fs.existsSync(swiftSrc)) {
        await new Promise((resolve) => {
          const swiftArgs = [
            "-O",
            swiftSrc,
            "-o",
            tmpBin,
            "-framework",
            "AppKit",
            "-framework",
            "QuartzCore",
            "-framework",
            "CoreGraphics",
          ];
          const proc = IS_APPLE_SILICON
            ? spawn("/usr/bin/arch", ["-arm64", "swiftc", ...swiftArgs], {
                stdio: ["ignore", "ignore", process.stderr],
              })
            : spawn("swiftc", swiftArgs, {
                stdio: ["ignore", "ignore", process.stderr],
              });
          proc.on("close", (code) => resolve(code === 0));
          proc.on("error", () => resolve(false));
        });
      }
    }

    if (fs.existsSync(tmpBin)) {
      fs.chmodSync(tmpBin, 0o755);
      spawnSync("codesign", ["--force", "--sign", "-", tmpBin], {
        stdio: "ignore",
      });
      fs.renameSync(tmpBin, targetHudBin);
      fs.writeFileSync(verStampFile, `${manifestVer}\n`, "utf-8");
    }
  } catch (err) {
    logErr(`Optional HUD setup skipped: ${err?.message || err}`);
  }
}

const pyExecutable = resolveOrBootstrapPython();
const targetHudBin = path.join(PLUGIN_DATA, "bin", "agy-hud");

if (IS_MAC) {
  // Non-blocking background stage so MCP handshake never waits on network/swiftc
  ensureMacHudBinaryAsync(targetHudBin);
}

const childEnv = {
  ...process.env,
  PYTHONIOENCODING: "utf-8",
  PYTHONUNBUFFERED: "1",
  PLUGIN_DATA,
  AGY_HUD_BIN: process.env.AGY_HUD_BIN || targetHudBin,
};

const mcpScript = path.join(PLUGIN_ROOT, "mcp_server.py");
const child = IS_APPLE_SILICON
  ? spawn("/usr/bin/arch", ["-arm64", pyExecutable, mcpScript], {
      stdio: ["pipe", "inherit", "inherit"],
      env: childEnv,
    })
  : spawn(pyExecutable, [mcpScript], {
      stdio: ["pipe", "inherit", "inherit"],
      env: childEnv,
    });

childStdin = child.stdin;
for (const chunk of stdinChunks) {
  childStdin.write(chunk);
}
stdinChunks.length = 0;

for (const sig of ["SIGINT", "SIGTERM"]) {
  process.on(sig, () => {
    if (!child.killed) {
      child.kill(sig);
    }
  });
}

child.on("exit", (code, signal) => {
  if (signal) {
    process.exit(1);
  }
  process.exit(code ?? 0);
});
