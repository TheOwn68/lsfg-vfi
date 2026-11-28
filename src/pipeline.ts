import { spawn, type ChildProcess } from "node:child_process";
import { closeSync, existsSync, mkdirSync, openSync, readdirSync, statfsSync, statSync, truncateSync, unlinkSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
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
  sequential: boolean;
  gpuDecode: boolean;
  tmpDir: string;
  sceneDetect: boolean;
  bigPipes: boolean;
  lowMem: boolean;
  parallel: boolean;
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

function cleanStaleShm(extra: string) {
  for (const dir of ["/dev/shm", tmpdir(), homedir(), extra].filter(Boolean)) {
    try {
      for (const name of readdirSync(dir)) {
        if (!name.startsWith("lsfg-vfi-") || !name.endsWith(".raw")) continue;
        const path = join(dir, name);
        try {
          if (Date.now() - statSync(path).mtimeMs > 30 * 60 * 1000)
            unlinkSync(path);
        } catch {
          // ignore
        }
      }
    } catch {
      // ignore
    }
  }
}

function shmDir(preferDisk = false): string {
  if (!preferDisk) {
    try {
      statfsSync("/dev/shm");
      return "/dev/shm";
    } catch {
      // fall through
    }
  }
  // /tmp is often tmpfs with the same memory limit as /dev/shm. Use the
  // home directory (a real disk) for large sequential files instead.
  return homedir();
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
    ...(opts.bigPipes ? ["--big-pipes"] : []),
    ...(opts.gpu ? ["--gpu", opts.gpu] : []),
  ];

  const decodeArgs = opts.gpuDecode
    ? [
        "-v", "error",
        "-y",
        "-hwaccel", "vaapi",
        "-hwaccel_device", "/dev/dri/renderD128",
        "-hwaccel_output_format", "vaapi",
        "-i", opts.input,
        "-vf", `scale_vaapi=w=${interp.width}:h=${interp.height}:mode=hq,hwdownload,format=rgba`,
        "-f", "rawvideo",
        "-pix_fmt", "rgba",
        "-",
      ]
    : [
        "-v", opts.sceneDetect ? "info" : "error",
        "-progress", "pipe:2", "-nostats", "-y",
        "-i", opts.input,
        ...(() => {
          const filters: string[] = [];
          if (opts.sceneDetect) filters.push("scdet=threshold=0.4");
          if (interp.height !== opts.height)
            filters.push(`scale=${interp.width}:${interp.height}:flags=${interp.height <= 540 ? "neighbor" : "bicubic"}`);
          return filters.length ? ["-vf", filters.join(",")] : [];
        })(),
        "-f", "rawvideo",
        "-pix_fmt", "rgba",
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
          `${interp.height !== opts.height ? `scale=${opts.width}:${opts.height}:flags=lanczos,` : ""}format=nv12,hwupload`,
          "-c:v",
          "h264_vaapi",
          "-qp",
          "20",
          ...(opts.lowMem ? ["-low_power", "1"] : []),
        ]
      : [
          "-vf",
          `${interp.height !== opts.height ? `scale=${opts.width}:${opts.height}:flags=lanczos,` : ""}format=yuv420p`,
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
  cleanStaleShm(opts.tmpDir);
  const frameCount = Math.max(1, Math.round(opts.duration * opts.fps));
  const frameBytes = interp.width * interp.height * 4;
  const inputBytes = frameCount * frameBytes;
  const outputBytes = inputBytes * opts.multiplier;
  const free = shmAvailable();
  const eightGiB = 8 * 1024 * 1024 * 1024;
  // Fast path: both input and output in shared memory, but capped so a long
  // or high-multiplier job cannot exhaust tmpfs (that caused SIGBUS at x8).
  // Pre-allocation catches real quota failures, so only a small margin is
  // needed. The old 1.5x margin pushed medium-length clips to the slow path.
  const fullShm = opts.shm && outputBytes < eightGiB
    && free > (inputBytes + outputBytes) * 1.1;
  // Sequential mode: decode all → generate all → encode all. Uses shared
  // memory when it fits, otherwise falls back to ordinary temp files.
  const sequentialFull = opts.sequential;
  // Middle path: shared input, streamed output.
  const inputShm = opts.shm && !fullShm && free > inputBytes * 2;
  let shmIn = "";
  let shmOut = "";
  let dir = shmDir(sequentialFull && free <= (inputBytes + outputBytes) * 1.1);
  if (fullShm || inputShm || sequentialFull || opts.parallel) {
    if (opts.tmpDir && (sequentialFull || !dir.startsWith("/dev/shm"))) {
      dir = opts.tmpDir;
      try { mkdirSync(dir, { recursive: true }); } catch { /* ignore */ }
    }
    const tag = `${process.pid}-${Date.now()}`;
    const candidateIn = join(dir, `lsfg-vfi-in-${tag}.raw`);
    const useTwoFiles = fullShm || sequentialFull;
    const candidateOut = useTwoFiles ? join(dir, `lsfg-vfi-out-${tag}.raw`) : "";
    let allocated = false;
    try {
      // Pre-allocate so a quota/tmpfs limit fails here, not midway through
      // the decode with a confusing "Disk quota exceeded".
      const fdIn = openSync(candidateIn, "w");
      truncateSync(fdIn, inputBytes);
      closeSync(fdIn);
      if (useTwoFiles) {
        const fdOut = openSync(candidateOut, "w");
        truncateSync(fdOut, outputBytes);
        closeSync(fdOut);
      }
      allocated = true;
    } catch (e) {
      try { unlinkSync(candidateIn); } catch { /* ignore */ }
      try { if (candidateOut) unlinkSync(candidateOut); } catch { /* ignore */ }
      onProgress(`shm allocation failed: ${e instanceof Error ? e.message : String(e)}`);
    }
    if (allocated) {
      shmIn = candidateIn;
      shmOut = candidateOut;
      onProgress(`${sequentialFull ? "sequential (decode all → generate all → encode all)" : "shared memory"}: ` +
        `${useTwoFiles ? "input+output" : "input"} ` +
        `(${(inputBytes / 1048576).toFixed(0)} MB in, ${(free / 1048576).toFixed(0)} MB free)`);
      decodeArgs[decodeArgs.length - 1] = shmIn;
      bridgeArgs.push("--shm-in", shmIn, "--frame-count", String(frameCount));
      if (useTwoFiles) bridgeArgs.push("--shm-out", shmOut);
    } else {
      onProgress("shared memory allocation failed — using pipes");
    }
  }

  const cleanup = () => {
    if (shmIn) { try { unlinkSync(shmIn); } catch { /* ignore */ } }
    if (shmOut) { try { unlinkSync(shmOut); } catch { /* ignore */ } }
  };

  if (opts.parallel && shmIn) {
    return new Promise((resolve, reject) => {
      const statLine = (line: string) =>
        line.startsWith("[") || /error|failed|invalid/i.test(line);
      const wait = (proc: ChildProcess, prefix: string): Promise<void> =>
        new Promise((res, rej) => {
          const flush = collectStderr(proc, (line) => {
            if (prefix.startsWith("bridge") && line.trim()) onProgress(line);
            else if (statLine(line)) onProgress(`${prefix}: ${line}`);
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
          onProgress("parallel: 2 lsfg instances on split frame ranges");
          // Decode into the shared input file first (fast), then both bridges
          // generate concurrently from their own ranges of that file.
          const decode = spawn(opts.ffmpeg, decodeArgs, { stdio: ["ignore", "ignore", "pipe"] });
          onProcess?.(decode);
          const dflush = collectStderr(decode, (line) => { if (statLine(line)) onProgress(`decode: ${line}`); });
          const dcode = await new Promise<number>((res, rej) => {
            decode.on("error", (e) => rej(new Error(`decode: ${e.message}`)));
            decode.on("close", (c) => { dflush(); res(c); });
          });
          if (dcode !== 0) throw new Error(`decode exited with ${dcode}`);

          const frameBytes = interp.width * interp.height * 4;
          const tag = `${process.pid}-p`;
          const out1 = join(dir, `lsfg-vfi-p1-${tag}.raw`);
          const out2 = join(dir, `lsfg-vfi-p2-${tag}.raw`);
          const half = Math.floor(frameCount / 2);
          for (const [f, frames] of [[out1, half], [out2, frameCount - half]] as const) {
            const fd = openSync(f, "w");
            truncateSync(fd, frames * opts.multiplier * frameBytes);
            closeSync(fd);
          }

          const mkArgs = (out: string, offset: number, count: number) => [
            "--dll", opts.dll,
            "--width", String(interp.width), "--height", String(interp.height),
            "--flow", String(opts.flow), "--multiplier", String(opts.multiplier),
            opts.performance ? "--performance" : "--no-performance",
            opts.fp16 ? "--fp16" : "--no-fp16",
            "--shm-in", shmIn, "--shm-out", out,
            "--frame-count", String(count), "--frame-offset", String(offset),
          ];
          const b1 = spawn(opts.bridge, mkArgs(out1, 0, half), { stdio: ["ignore", "ignore", "pipe"] });
          const b2 = spawn(opts.bridge, mkArgs(out2, half, frameCount - half), { stdio: ["ignore", "ignore", "pipe"] });
          onProcess?.(b1); onProcess?.(b2);
          await Promise.all([wait(b1, "bridge-1"), wait(b2, "bridge-2")]);

          const merged = `concat:${out1}|${out2}`;
          const inPos = encodeArgs.indexOf("-i");
          encodeArgs[inPos + 1] = merged;
          await wait(spawn(opts.ffmpeg, encodeArgs, { stdio: ["ignore", "ignore", "pipe"] }), "encode");
          for (const f of [out1, out2]) { try { unlinkSync(f); } catch { /* ignore */ } }
          cleanup();
          resolve();
        } catch (e) {
          cleanup();
          reject(e instanceof Error ? e : new Error(String(e)));
        }
      })();
    });
  }

  if (shmOut) {
    return new Promise((resolve, reject) => {
      const wait = (proc: ChildProcess, prefix: string): Promise<void> =>
        new Promise((res, rej) => {
          const flush = collectStderr(proc, (line) => {
            if (prefix === "bridge" && line.trim()) onProgress(line);
            else if (prefix !== "bridge" && (line.startsWith("[") || /error|failed|invalid/i.test(line)))
              onProgress(line);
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
          // Full shared memory: sequential stages, each as fast as possible.
          // The encoder reads the completed output file after the bridge exits.
          const inPos = encodeArgs.indexOf("-i");
          encodeArgs[inPos + 1] = shmOut;
          const run = (cmd: string, args: string[], prefix: string, stdio?: ChildProcess["stdio"]) => {
            const proc = spawn(cmd, args, { stdio: stdio ?? ["ignore", "ignore", "pipe"] });
            onProcess?.(proc);
            return wait(proc, prefix);
          };
          if (sequentialFull) {
            await run(opts.ffmpeg, decodeArgs, "decode");
            await run(opts.bridge, bridgeArgs, "bridge");
          } else {
            // Decode and generate overlap: the bridge polls the shared input
            // file and starts on each frame as the decoder writes it.
            await Promise.all([
              run(opts.ffmpeg, decodeArgs, "decode"),
              run(opts.bridge, bridgeArgs, "bridge"),
            ]);
          }
          await run(opts.ffmpeg, encodeArgs, "encode");
          cleanup();
          resolve();
        } catch (e) {
          cleanup();
          reject(e instanceof Error ? e : new Error(String(e)));
        }
      })();
    });
  }

  if (!shmOut && shmIn) {
    return new Promise((resolve, reject) => {
      const wait = (proc: ChildProcess, prefix: string): Promise<void> =>
        new Promise((res, rej) => {
          const flush = collectStderr(proc, (line) => {
            if (prefix === "bridge" && line.trim()) onProgress(line);
            else if (prefix !== "bridge" && (line.startsWith("[") || /error|failed|invalid/i.test(line)))
              onProgress(line);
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

    // Surface generation progress and any ffmpeg errors, but hide the
    // per-frame stats. Stderr is still drained so the pipes keep flowing.
    const drain = (proc: ChildProcess) =>
      collectStderr(proc, (line) => {
        if (line.startsWith("[") || /error|failed|invalid/i.test(line) || /scene/i.test(line))
          onProgress(line);
      });
    const flushDecode = drain(decode);
    const flushBridge = collectStderr(bridge, (line) => onProgress(line));
    const flushEncode = drain(encode);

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
