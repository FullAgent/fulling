CREATE ROLE fj_runtime LOGIN NOSUPERUSER NOBYPASSRLS;
GRANT SELECT, INSERT ON fj_requests, fj_jobs, fj_versions, fj_rows, fj_pages TO fj_runtime;
GRANT UPDATE (state, attempt, lease_until, checkpoint, progress, result, error, resource)
 ON fj_jobs TO fj_runtime;
