import type { Job } from "./job.ts";

export function summarizeJob(job: Job): string {
  if (job.isDone || job.status === "completed") {
    return `${job.id}: completed (${job.resultUrl ?? ""})`;
  }
  if (job.isFailed || job.status === "failed") {
    return `${job.id}: failed (${job.error ?? ""})`;
  }
  if (job.isRunning || job.status === "running") {
    return `${job.id}: running (${job.progressPct ?? 0}%)`;
  }
  if (job.status === "queued") {
    return `${job.id}: queued`;
  }
  return `${job.id}: unknown`;
}
