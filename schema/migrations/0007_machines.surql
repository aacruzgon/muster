-- Machine samples (GitHub #227, the first slice of #226; docs/data-model.md, "Machine
-- samples"): what each machine where agents work reports about its load, once a minute,
-- kept six hours. Numbers only: never a process name or a command line.
--
-- Checked on 4.0.1: a new table only, so no row of another table changes, nothing needs a
-- named migration, and a second run of the file changes nothing. An int written to a float
-- field is stored as a float.

-- machine_sample:['debian', d'2026-12-11T17:42:00Z']: one machine's samples are one key range,
-- in time order; the time is musterd's clock when it received the sample. No change feed:
-- nothing reads its changes. Kept six hours (muster_core::MachineSample::RETENTION): the
-- cleanup deletes older ones by machine_sample_age.
DEFINE TABLE IF NOT EXISTS machine_sample SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS machine ON machine_sample TYPE string;    -- the token's machine, 'debian'
DEFINE FIELD IF NOT EXISTS at      ON machine_sample TYPE datetime;  -- musterd's clock
DEFINE FIELD IF NOT EXISTS cpus    ON machine_sample TYPE int ASSERT $value >= 1;
DEFINE FIELD IF NOT EXISTS load    ON machine_sample TYPE float ASSERT $value >= 0;  -- 1-minute load average
DEFINE FIELD IF NOT EXISTS cpu_pressure ON machine_sample TYPE option<float>       -- Linux PSI some avg60, percent
  ASSERT $value = NONE OR ($value >= 0 AND $value <= 100);
DEFINE FIELD IF NOT EXISTS memory_total_mib     ON machine_sample TYPE int ASSERT $value >= 0;
DEFINE FIELD IF NOT EXISTS memory_available_mib ON machine_sample TYPE int ASSERT $value >= 0;
DEFINE FIELD IF NOT EXISTS memory_pressure ON machine_sample TYPE option<float>    -- Linux PSI some avg60, percent
  ASSERT $value = NONE OR ($value >= 0 AND $value <= 100);
DEFINE FIELD IF NOT EXISTS memory_level ON machine_sample TYPE option<'normal' | 'warn' | 'critical'>;  -- macOS only
DEFINE FIELD IF NOT EXISTS swap_total_mib ON machine_sample TYPE int ASSERT $value >= 0;
DEFINE FIELD IF NOT EXISTS swap_used_mib  ON machine_sample TYPE int ASSERT $value >= 0;
DEFINE FIELD IF NOT EXISTS disk_total_mib ON machine_sample TYPE int ASSERT $value >= 0;
DEFINE FIELD IF NOT EXISTS disk_free_mib  ON machine_sample TYPE int ASSERT $value >= 0;
DEFINE FIELD IF NOT EXISTS gpus ON machine_sample TYPE array<object> DEFAULT [];   -- one per nvidia-smi GPU
DEFINE FIELD IF NOT EXISTS gpus.*.busy_percent     ON machine_sample TYPE int ASSERT $value >= 0 AND $value <= 100;
DEFINE FIELD IF NOT EXISTS gpus.*.memory_used_mib  ON machine_sample TYPE int ASSERT $value >= 0;
DEFINE FIELD IF NOT EXISTS gpus.*.memory_total_mib ON machine_sample TYPE int ASSERT $value >= 0;
DEFINE INDEX IF NOT EXISTS machine_sample_age ON machine_sample FIELDS at;  -- the cleanup's and GET /v1/machines' range
