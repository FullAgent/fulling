CREATE TABLE fj_requests (
 tenant text NOT NULL, actor text NOT NULL, method text NOT NULL, path text NOT NULL,
 key text NOT NULL, digest bytea NOT NULL, operation text NOT NULL DEFAULT gen_random_uuid()::text,
 created timestamptz NOT NULL DEFAULT clock_timestamp(),
 PRIMARY KEY(tenant,actor,method,path,key), UNIQUE(tenant,operation)
);
CREATE TABLE fj_jobs (
 tenant text NOT NULL, id text NOT NULL, actor text NOT NULL, generation text NOT NULL,
 tier text NOT NULL CHECK(tier IN ('interactive','batch')),
 state text NOT NULL DEFAULT 'queued' CHECK(state IN ('queued','running','failed','succeeded','cancelled')),
 created timestamptz NOT NULL DEFAULT clock_timestamp(), attempt bigint NOT NULL DEFAULT 0,
 lease_until timestamptz, input jsonb NOT NULL, checkpoint jsonb, progress jsonb NOT NULL DEFAULT '{}',
 result jsonb, error jsonb, resource text,
 PRIMARY KEY(tenant,id), FOREIGN KEY(tenant,id) REFERENCES fj_requests(tenant,operation),
 CHECK ((state='running')=(lease_until IS NOT NULL)),
 CHECK ((state='failed')=(error IS NOT NULL)),
 CHECK ((state='succeeded')=(result IS NOT NULL)),
 CHECK (resource IS NULL OR state='succeeded')
);
CREATE INDEX fj_pending ON fj_jobs(tier DESC,created) WHERE state IN ('queued','running');
CREATE INDEX fj_running ON fj_jobs(tenant,lease_until) WHERE state='running';
CREATE TABLE fj_versions (
 tenant text NOT NULL, dataset text NOT NULL, version text NOT NULL,
 seq bigint GENERATED ALWAYS AS IDENTITY, PRIMARY KEY(tenant,dataset,version),
 FOREIGN KEY(tenant,version) REFERENCES fj_jobs(tenant,id)
);
CREATE INDEX fj_latest ON fj_versions(tenant,dataset,seq DESC);
CREATE TABLE fj_rows (
 tenant text NOT NULL, version text NOT NULL, pos bigint NOT NULL, item jsonb NOT NULL,
 PRIMARY KEY(tenant,version,pos), FOREIGN KEY(tenant,version) REFERENCES fj_jobs(tenant,id)
);
CREATE TABLE fj_pages (
 token text PRIMARY KEY DEFAULT gen_random_uuid()::text, tenant text NOT NULL, actor text NOT NULL,
 generation text NOT NULL, dataset text NOT NULL, version text NOT NULL, pos bigint NOT NULL,
 expires timestamptz NOT NULL DEFAULT clock_timestamp()+interval '1 hour',
 FOREIGN KEY(tenant,dataset,version) REFERENCES fj_versions(tenant,dataset,version)
);
CREATE INDEX fj_expiry ON fj_pages(expires);

DO $$
DECLARE t text;
BEGIN
 FOREACH t IN ARRAY ARRAY['fj_requests','fj_jobs','fj_versions','fj_rows','fj_pages'] LOOP
  EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', t);
  EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', t);
  EXECUTE format($policy$CREATE POLICY tenant_only ON %I USING
    (tenant = nullif(current_setting('app.tenant_id',true),''))$policy$, t);
 END LOOP;
END $$;
