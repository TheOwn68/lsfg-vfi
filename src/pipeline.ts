import { spawn, type ChildProcess } from "node:child_process";
import { existsSync, statfsSync, unlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

export interface RunOptions {
  input: string;
  output: string;
  dll: string;
  bridge: string;
  ffmpeg: string;
  ffprobe: string;
  width: number;
  height: number;
  fps: number;
  multiplier: number;
  flow: number;
  performance: boolean;
  fp16: boolean;
  gpu: string;
  audio: boolean;
  vaapi: boolean;
  interpHeight: number; // 0 = full resolution
  shm: boolean;
  duration: number;
}

export function scaledSize(width: number, height: number, targetHeight: number) {
  if (!targetHeight || targetHeight >= height) return { width, height };
  const h = targetHeight - (targetHeight % 2);
  const w = Math.round((width * h) / height / 2) * 2;
  return { width: w, height: h };
}

export type Progress = (line: string) => void;

export function probe(ffprobe: string, input: string) {
  return new Promise<{ width: number; height: number; fps: number; duration: number }>(
    (resolve, reject) => {
      const proc = spawn(
        ffprobe,
        [
          "-v",
          "error",
          "-select_streams",
          "v:0",
          "-show_entries",
          "stream=width,height,r_frame_rate:format=duration",
          "-of",
          "json",
          input,
        ],
        { stdio: ["ignore", "pipe", "pipe"] }
      );
      let stdout = "";
      let stderr = "";
      proc.stdout.on("data", (d: Buffer) => (stdout += d.toString()));
      proc.stderr.on("data", (d: Buffer) => (stderr += d.toString()));
      proc.on("error", reject);
      proc.on("close", (code) => {
        if (code !== 0) return reject(new Error(stderr || "ffprobe failed"));
        try {
          const data = JSON.parse(stdout);
          const stream = data.streams?.[0] ?? {};
          const [num, den] = (stream.r_frame_rate ?? "30/1").split("/").map(Number);
          resolve({
            width: Number(stream.width) || 0,
            height: Number(stream.height) || 0,
            fps: den ? num / den : 30,
            duration: Number(data.format?.duration) || 0,
          });
        } catch (e) {
          reject(e);
        }
      });
    }
  );
}

function collectStderr(proc: ChildProcess, onLine: Progress) {
  let buffer = "";
  proc.stderr?.on("data", (d: Buffer) => {
    buffer += d.toString();
    const lines = buffer.split(/\r?\n/);
    buffer = lines.pop() ?? "";
    for (const line of lines) {
      if (line.trim()) onLine(line);
    }
  });
  return () => {
    if (buffer.trim()) onLine(buffer);
  };
}

function shmAvailable(): number {
  for (const dir of ["/dev/shm", tmpdir()]) {
    try {
      const st = statfsSync(dir);
      return Number(st.bsize) * Number(st.bavail);
    } catch {
      // try next
    }
  }
  return 0;
}

function shmDir(): string {
  try {
    statfsSync("/dev/shm");
    return "/dev/shm";
  } catch {
    return tmpdir();
  }
}

export function runPipeline(
  opts: RunOptions,
  onProgress: Progress,
  onProcess?: (proc: ChildProcess) => void
): Promise<void> {
  for (const [name, path] of [
    ["input", opts.input],
    ["DLL", opts.dll],
    ["bridge", opts.bridge],
    ["ffmpeg", opts.ffmpeg],
  ] as const) {
    if (!existsSync(path)) return Promise.reject(new Error(`${name} not found: ${path}`));
  }

  const interp = scaledSize(opts.width, opts.height, opts.interpHeight);
  const targetFps = opts.fps * opts.multiplier;
  const bridgeArgs = [
    "--dll",
    opts.dll,
    "--width",
    String(interp.width),
    "--height",
    String(interp.height),
    "--flow",
    String(opts.flow),
    "--multiplier",
    String(opts.multiplier),
    opts.performance ? "--performance" : "--no-performance",
    opts.fp16 ? "--fp16" : "--no-fp16",
    ...(opts.gpu ? ["--gpu", opts.gpu] : []),
  ];

  const decodeArgs = [
    "-v",
    "error",
    "-progress",
    "pipe:2",
    "-nostats",
    "-y",
    "-i",
    opts.input,
    ...(interp.height !== opts.height
      ? ["-vf", `scale=${interp.width}:${interp.height}`]
      : []),
    "-f",
    "rawvideo",
    "-pix_fmt",
    "rgba",
    "-",
  ];

  const encodeArgs = [
    "-v",
    "error",
    "-progress",
    "pipe:2",
    "-nostats",
    ...(opts.vaapi
      ? [
          "-init_hw_device",
          "vaapi=va:/dev/dri/renderD128",
          "-filter_hw_device",
          "va",
        ]
      : []),
    "-f",
    "rawvideo",
    "-pix_fmt",
    "rgba",
    "-s",
    `${interp.width}x${interp.height}`,
    "-r",
    String(targetFps),
    "-i",
    "-",
    // Audio input must be declared before output options like -vf / -map.
    ...(opts.audio ? ["-i", opts.input] : []),
    ...(opts.vaapi
      ? [
          "-vf",
          `${interp.height !== opts.height ? `scale=${opts.width}:${opts.height},` : ""}format=nv12,hwupload`,
          "-c:v",
          "h264_vaapi",
          "-qp",
          "20",
        ]
      : [
          "-vf",
          `${interp.height !== opts.height ? `scale=${opts.width}:${opts.height},` : ""}format=yuv420p`,
          "-c:v",
          "libx264",
          "-preset",
          "fast",
          "-crf",
          "18",
        ]),
    ...(opts.audio ? ["-map", "0:v:0", "-map", "1:a:0?", "-c:a", "copy"] : []),
    "-y",
    opts.output,
  ];

  // Shared-memory mode: frame bytes go through /dev/shm (mmap in the bridge)
  // instead of two 8 MB pipe copies. Guarded by available shm space.
  // Shared memory is used for the DECODE side only: the output stream stays
  // a pipe so memory use is bounded regardless of multiplier or clip length.
  const frameCount = Math.max(1, Math.round(opts.duration * opts.fps));
  const inputBytes = frameCount * interp.width * interp.height * 4;
  const needed = inputBytes + 128 * 1024 * 1024;
  const free = shmAvailable();
  const shmEnabled = opts.shm && free > needed * 2;
  let shmIn = "";
  if (shmEnabled) {
    const dir = shmDir();
    const tag = `${process.pid}-${Date.now()}`;
    shmIn = join(dir, `lsfg-vfi-in-${tag}.raw`);
    writeFileSync(shmIn, "");
    onProgress(`shared-memory input (${(inputBytes / 1048576).toFixed(0)} MB, ${(free / 1048576).toFixed(0)} MB free)`);
    decodeArgs[decodeArgs.length - 1] = shmIn;
    bridgeArgs.push("--shm-in", shmIn, "--frame-count", String(frameCount));
  }

  const cleanup = () => {
    if (shmIn) { try { unlinkSync(shmIn); } catch { /* ignore */ } }
  };

  if (shmEnabled) {
    return new Promise((resolve, reject) => {
      const wait = (proc: ChildProcess, prefix: string): Promise<void> =>
        new Promise((res, rej) => {
          const flush = collectStderr(proc, (line) => {
            if (/^(frame|progress)=/.test(line) || line.startsWith("["))
              onProgress(`${prefix}: ${line}`);
          });
          proc.on("error", (e) => { flush(); rej(new Error(`${prefix}: ${e.message}`)); });
          proc.on("close", (code) => {
            flush();
            if (code === 0) res();
            else rej(new Error(`${prefix} exited with ${code}`));
          });
        });

      void (async () => {
        try {
          // All three run concurrently: decode writes into shared memory,
          // the bridge maps frames as they arrive, encode consumes its output.
          const decode = spawn(opts.ffmpeg, decodeArgs, { stdio: ["ignore", "ignore", "pipe"] });
          const bridge = spawn(opts.bridge, bridgeArgs, { stdio: ["ignore", "pipe", "pipe"] });
          const encode = spawn(opts.ffmpeg, encodeArgs, { stdio: ["pipe", "ignore", "pipe"] });
          onProcess?.(decode);
          onProcess?.(bridge);
          onProcess?.(encode);
          bridge.stdout!.pipe(encode.stdin!);
          await Promise.all([
            wait(decode, "decode"),
            wait(bridge, "bridge"),
            wait(encode, "encode"),
          ]);
          cleanup();
          resolve();
        } catch (e) {
          cleanup();
          reject(e instanceof Error ? e : new Error(String(e)));
        }
      })();
    });
  }

  return new Promise((resolve, reject) => {
    const decode = spawn(opts.ffmpeg, decodeArgs, { stdio: ["ignore", "pipe", "pipe"] });
    const bridge = spawn(opts.bridge, bridgeArgs, { stdio: ["pipe", "pipe", "pipe"] });
    const encode = spawn(opts.ffmpeg, encodeArgs, { stdio: ["pipe", "pipe", "pipe"] });

    onProcess?.(decode);
    onProcess?.(bridge);
    onProcess?.(encode);

    const statLine = (line: string) =>
      /^(frame|progress)=/.test(line) || line.startsWith("[");
    const flushDecode = collectStderr(decode, (line) => {
      if (statLine(line)) onProgress(`decode: ${line}`);
    });
    const flushBridge = collectStderr(bridge, (line) => onProgress(line));
    const flushEncode = collectStderr(encode, (line) => {
      if (statLine(line)) onProgress(`encode: ${line}`);
    });

    decode.stdout!.pipe(bridge.stdin!);
    bridge.stdout!.pipe(encode.stdin!);

    let settled = false;
    const finish = (err?: Error) => {
      if (settled) return;
      settled = true;
      flushDecode();
      flushBridge();
      flushEncode();
      if (err) reject(err);
      else resolve();
    };

    decode.on("error", (e) => finish(new Error(`ffmpeg decode: ${e.message}`)));
    bridge.on("error", (e) => finish(new Error(`bridge: ${e.message}`)));
    encode.on("error", (e) => finish(new Error(`ffmpeg encode: ${e.message}`)));

    encode.on("close", (code) => {
      decode.kill();
      bridge.kill();
      if (code === 0) finish();
      else finish(new Error(`ffmpeg encode exited with ${code}`));
    });
  });
}
