# Manual evaluation without the scripts

When no supported agent CLI or script runner is available, follow the same isolated
layout by hand for each case and configuration:

1. Copy the case's files into a new, empty directory outside every repository,
   under a neutral name. Agents load instruction files from the working directory
   and its parents, and a workspace path names the case, the configuration, and the
   skill.
2. Start a fresh session in that directory, with the skill for one configuration
   and without it for the other. Send the case prompt exactly as written: no role
   preamble, no note about where to work, nothing about evaluation, and no request
   to report which skills were used; read that from the transcript.
3. Save the final response, the transcript, and the diff against the copied files
   under `iteration-N/eval-<name>/<config>/run-1/outputs/`, then grade using the
   grader reference named in `SKILL.md`.

A sub-agent keeps a run's context clean only if it can start in that directory;
one that starts in your repository, or has to be told where to work, sees the
repository's instructions or the path. Otherwise use separate sessions. Never grade
a run in the same context that produced it.
