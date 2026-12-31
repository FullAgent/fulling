-- Administrator-owned allowlist and consistent, ordered upstream snapshots.
CREATE TABLE fi_domains(tenant text, domain text, PRIMARY KEY(tenant,domain));
CREATE TABLE fi_sources(tenant text, domain text NOT NULL, connection_id text, namespace text, relation text,
 watermark bigint NOT NULL, records jsonb NOT NULL CHECK(jsonb_typeof(records)='array' AND octet_length(records::text)<=4194304),
 PRIMARY KEY(tenant,connection_id,namespace,relation));
CREATE TABLE fi_inputs(tenant text, job text, payload bytea NOT NULL CHECK(octet_length(payload)<=8388608),
 PRIMARY KEY(tenant,job), FOREIGN KEY(tenant,job) REFERENCES fj_jobs(tenant,id));
CREATE TABLE fi_versions(tenant text, resource text, version bigint, job text NOT NULL, metadata jsonb NOT NULL, units jsonb NOT NULL,
 PRIMARY KEY(tenant,resource,version), FOREIGN KEY(tenant,job) REFERENCES fi_inputs);
CREATE TABLE fi_reviews(tenant text,id text,resource text NOT NULL,version bigint NOT NULL,slot int NOT NULL,quote text NOT NULL,kind text NOT NULL,
 PRIMARY KEY(tenant,id), FOREIGN KEY(tenant,resource,version) REFERENCES fi_versions);
CREATE TABLE fi_overrides(tenant text,id text,actor text NOT NULL,key_hash bytea NOT NULL,change jsonb NOT NULL,created timestamptz DEFAULT clock_timestamp(),
 PRIMARY KEY(tenant,id), FOREIGN KEY(tenant,id) REFERENCES fi_reviews);
DO $$ DECLARE t text; BEGIN
 FOREACH t IN ARRAY ARRAY['fi_domains','fi_sources','fi_inputs','fi_versions','fi_reviews','fi_overrides'] LOOP
 EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY',t);
 EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY',t);
 EXECUTE format('CREATE POLICY isolate ON %I USING (tenant=current_setting(''app.tenant_id'',true)) WITH CHECK (tenant=current_setting(''app.tenant_id'',true))',t);
 END LOOP;
END $$;
