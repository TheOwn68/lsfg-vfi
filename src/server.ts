import type { ChildProcess } from "node:child_process";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { detect } from "./detect";
import { probe, runPipeline, type RunOptions } from "./pipeline";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const html = readFileSync(join(root, "src", "index.html"), "utf8");

interface Job {
  running: boolean;
  lines: string[];
  error: string | null;
  done: boolean;
  processes: ChildProcess[];
}

const jobs = new Map<string, Job>();
let nextJob = 0;

function json(data: unknown, status = 200) {
  return new Response(JSON.stringify(data), {
    status,
    headers: { "content-type": "application/json" },
  });
}

const server = Bun.serve({
  port: Number(process.env.PORT ?? 31340),
  hostname: "127.0.0.1",
  async fetch(req) {
    const url = new URL(req.url);

    if (url.pathname === "/" || url.pathname === "/index.html") {
      return new Response(html, { headers: { "content-type": "text/html; charset=utf-8" } });
    }

    if (url.pathname === "/api/detect" && req.method === "GET") {
      return json(detect(root));
    }

    if (url.pathname === "/api/probe" && req.method === "POST") {
      try {
        const body = (await req.json()) as { path?: string };
        if (!body.path) return json({ error: "path required" }, 400);
        const found = detect(root);
        if (!found.ffprobe) return json({ error: "ffprobe not found" }, 500);
        const info = await probe(found.ffprobe, body.path);
        return json(info);
      } catch (e) {
        return json({ error: String(e) }, 500);
      }
    }

    if (url.pathname === "/api/run" && req.method === "POST") {
      try {
        const body = (await req.json()) as Partial<RunOptions>;
        const found = detect(root);
        const opts: RunOptions = {
          input: String(body.input ?? ""),
          output: String(body.output ?? ""),
          dll: String(body.dll ?? found.dll ?? ""),
          bridge: String(body.bridge ?? found.bridge ?? ""),
          ffmpeg: String(body.ffmpeg ?? found.ffmpeg ?? ""),
          ffprobe: String(body.ffprobe ?? found.ffprobe ?? ""),
          width: Number(body.width) || 0,
          height: Number(body.height) || 0,
          fps: Number(body.fps) || 30,
          multiplier: Number(body.multiplier) || 2,
          flow: Number(body.flow) || 0.5,
          performance: body.performance !== false,
          fp16: body.fp16 === true,
          gpu: String(body.gpu ?? found.gpu ?? ""),
          audio: body.audio !== false,
          vaapi: body.vaapi !== false,
          interpHeight: Number(body.interpHeight) || 0,
          upscaleTo: Number(body.upscaleTo) || 0,
          interpolate: body.interpolate !== false,
          upscale: body.upscale === true,
          gpuUpscale: body.gpuUpscale === true,
          shm: body.shm === true,
          duration: Number(body.duration) || 0,
          sequential: body.sequential === true,
          gpuDecode: body.gpuDecode === true,
          tmpDir: String(body.tmpDir ?? ""),
          sceneDetect: body.sceneDetect === true,
          bigPipes: body.bigPipes === true,
          lowMem: body.lowMem === true,
        };

        if (!opts.input || !opts.output) return json({ error: "input and output required" }, 400);

        const id = `job-${++nextJob}`;
        const job: Job = { running: true, lines: [], error: null, done: false, processes: [] };
        jobs.set(id, job);
        const jobStart = Date.now();

        void runPipeline(
          opts,
          (line) => {
            job.lines.push(line);
            // Keep all lines so the GUI can track progress by index for
            // long videos (a 10-min clip produces thousands of lines).
            if (job.lines.length > 100000) job.lines.shift();
          },
          (proc) => job.processes.push(proc)
        )
          .then(() => {
            job.lines.push(`Done in ${((Date.now() - jobStart) / 1000).toFixed(1)}s`);
            job.running = false;
            job.done = true;
          })
          .catch((e) => {
            job.running = false;
            job.error = e instanceof Error ? e.message : String(e);
          });

        return json({ id });
      } catch (e) {
        return json({ error: String(e) }, 500);
      }
    }

    if (url.pathname === "/api/status" && req.method === "GET") {
      const id = url.searchParams.get("job");
      const job = id ? jobs.get(id) : undefined;
      if (!job) return json({ error: "unknown job" }, 404);
      return json(job);
    }

    if (url.pathname === "/api/stop" && req.method === "POST") {
      const body = (await req.json()) as { job?: string };
      const job = body.job ? jobs.get(body.job) : undefined;
      if (!job) return json({ error: "unknown job" }, 404);
      job.running = false;
      job.error = "Stopped by user";
      for (const proc of job.processes) proc.kill();
      return json({ ok: true });
    }

    if (url.pathname === "/api/pick" && req.method === "POST") {
      const proc = Bun.spawn(["zenity", "--file-selection", "--title=Select video"], {
        stdout: "pipe",
        stderr: "ignore",
      });
      const out = await new Response(proc.stdout).text();
      return json({ path: out.trim() });
    }

    if (url.pathname === "/api/pick-folder" && req.method === "POST") {
      const proc = Bun.spawn(
        ["zenity", "--file-selection", "--directory", "--title=Select output folder"],
        { stdout: "pipe", stderr: "ignore" }
      );
      const out = await new Response(proc.stdout).text();
      return json({ path: out.trim() });
    }

    if (url.pathname === "/api/open" && req.method === "POST") {
      const body = (await req.json()) as { path?: string };
      if (body.path) {
        void Bun.spawn(["xdg-open", body.path], { stdout: "ignore", stderr: "ignore" });
      }
      return json({ ok: true });
    }

    return new Response("Not found", { status: 404 });
  },
});

console.log(`lsfg-vfi GUI: http://${server.hostname}:${server.port}`);
