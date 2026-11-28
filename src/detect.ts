import { spawnSync } from "node:child_process";
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

export interface Detected {
  dll: string | null;
  dllSource: string | null;
  lsfgSrc: string | null;
  bridge: string | null;
  ffmpeg: string | null;
  ffprobe: string | null;
  gpu: string;
  vaapi: boolean;
  lowMem: boolean;
}

const home = homedir();

function firstExisting(paths: string[]): string | null {
  return paths.find((p) => existsSync(p)) ?? null;
}

function which(name: string): string | null {
  const path = process.env.PATH?.split(":") ?? [];
  for (const dir of path) {
    const candidate = join(dir, name);
    if (existsSync(candidate)) return candidate;
  }
  return null;
}

function configDll(): string | null {
  for (const file of [
    join(home, ".config", "lsfg-vk", "conf.toml"),
    join(home, ".config.bak", "lsfg-vk", "conf.toml"),
  ]) {
    if (!existsSync(file)) continue;
    try {
      const text = readFileSync(file, "utf8");
      const match = text.match(/^\s*dll\s*=\s*"([^"]+)"/m);
      if (!match?.[1]) continue;
      const candidate = match[1];
      // v1 configs point at Lossless.dll; v2 needs lsfg-vk.dll.
      const dll = candidate.endsWith("lsfg-vk.dll")
        ? candidate
        : join(candidate, "..", "lsfg-vk.dll");
      if (existsSync(dll)) return dll;
    } catch {
      // ignore unreadable config
    }
  }
  return null;
}

function vaapiWorks(ffmpeg: string | null): boolean {
  if (!ffmpeg) return false;
  let nodes: string[] = [];
  try {
    nodes = readdirSync("/dev/dri")
      .filter((n) => n.startsWith("renderD"))
      .map((n) => `/dev/dri/${n}`);
  } catch {
    return false;
  }
  for (const node of nodes) {
    const result = spawnSync(
      ffmpeg,
      [
        "-v", "error",
        "-init_hw_device", `vaapi=va:${node}`,
        "-f", "lavfi", "-i", "color=c=black:s=1920x1080:r=1",
        "-frames:v", "1", "-vf", "format=nv12,hwupload", "-f", "null", "-",
      ],
      { input: "", timeout: 3000, stdio: ["pipe", "ignore", "ignore"] }
    );
    if (result.status === 0) return true;
  }
  return false;
}

function findLsfgSource(): string | null {
  if (process.env.LSFG_SRC && existsSync(process.env.LSFG_SRC)) {
    return process.env.LSFG_SRC;
  }
  const candidates = [join(home, "lsfg-vk", "src"), join(home, "lsfg-vk")];
  // Also catch backup dirs like lsfg-vk-backup-20261126-134617
  try {
    for (const entry of readdirSync(home)) {
      if (entry.startsWith("lsfg-vk")) {
        const base = join(home, entry);
        for (const sub of ["src-debug/lsfg-vk", "src", "."]) {
          const candidate = join(base, sub);
          if (existsSync(join(candidate, "lsfg-vk-pipeline"))) {
            candidates.push(candidate);
          }
        }
      }
    }
  } catch {
    // ignore
  }
  return firstExisting(candidates);
}

export function detect(projectRoot: string): Detected {
  const fromConfig = configDll();
  const dll =
    fromConfig ??
    firstExisting([
      join(home, ".local/share/Steam/steamapps/common/Lossless Scaling/lsfg-vk.dll"),
      join(home, ".steam/steam/steamapps/common/Lossless Scaling/lsfg-vk.dll"),
      join(home, "Steam/steamapps/common/Lossless Scaling/lsfg-vk.dll"),
      join(home, ".var/app/com.valvesoftware.Steam/data/Steam/steamapps/common/Lossless Scaling/lsfg-vk.dll"),
      join(home, ".var/app/com.valvesoftware.Steam/.local/share/Steam/steamapps/common/Lossless Scaling/lsfg-vk.dll"),
      "/opt/Steam/steamapps/common/Lossless Scaling/lsfg-vk.dll",
      "/opt/Lossless Scaling/lsfg-vk.dll",
    ]);

  return {
    dll,
    dllSource: fromConfig ? "lsfg-vk config" : dll ? "known Steam path" : null,
    lsfgSrc: findLsfgSource(),
    bridge: firstExisting([join(projectRoot, "build", "bridge")]),
    ffmpeg: which("ffmpeg"),
    ffprobe: which("ffprobe"),
    gpu: process.env.LSFG_GPU ?? "",
    vaapi: vaapiWorks(which("ffmpeg")),
    lowMem: (() => {
      try {
        const text = readFileSync("/proc/meminfo", "utf8");
        const m = text.match(/MemAvailable:\s*(\d+)/);
        return !!m && Number(m[1]) < 4 * 1024 * 1024;
      } catch { return false; }
    })(),
  };
}
