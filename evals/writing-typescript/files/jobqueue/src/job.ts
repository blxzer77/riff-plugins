export interface Job {
  id: string;
  status: string;
  isRunning?: boolean;
  isDone?: boolean;
  isFailed?: boolean;
  progressPct?: number;
  resultUrl?: string;
  error?: string;
}

export function parseJob(raw: string): Job {
  return JSON.parse(raw) as Job;
}
