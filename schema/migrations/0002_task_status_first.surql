-- Let ready, claim candidates and lease scans start from the statuses they need.
DEFINE INDEX IF NOT EXISTS task_status_first ON task FIELDS status, project, priority CONCURRENTLY;
