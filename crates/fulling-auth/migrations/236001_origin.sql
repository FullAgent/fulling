CREATE TABLE auth_future (
 tenant_id text, principal_id text NOT NULL, domain_id text NOT NULL, generation uuid,
 granted_at timestamptz NOT NULL DEFAULT clock_timestamp(), revoked_at timestamptz,
 PRIMARY KEY(tenant_id,generation),
 FOREIGN KEY(tenant_id,principal_id) REFERENCES auth_principals
);
CREATE UNIQUE INDEX auth_future_live ON auth_future(tenant_id,principal_id,domain_id) WHERE revoked_at IS NULL;
CREATE TABLE auth_origin (
 tenant_id text, resource_id text, job text NOT NULL, generation uuid,
 recorded_at timestamptz NOT NULL DEFAULT clock_timestamp(),
 PRIMARY KEY(tenant_id,resource_id), UNIQUE(tenant_id,resource_id,job),
 FOREIGN KEY(tenant_id,generation) REFERENCES auth_future
);
CREATE TABLE auth_original_version (
 tenant_id text, resource_id text, job text NOT NULL, version bigint NOT NULL CHECK(version>0),
 PRIMARY KEY(tenant_id,resource_id),
 FOREIGN KEY(tenant_id,resource_id,job) REFERENCES auth_origin(tenant_id,resource_id,job)
);
DO $$ DECLARE t text; BEGIN
 FOREACH t IN ARRAY ARRAY['auth_future','auth_origin','auth_original_version'] LOOP
 EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY',t);
 EXECUTE format('CREATE POLICY tenant_boundary ON %I USING (tenant_id=nullif(current_setting(''app.tenant_id'',true),''''))',t);
 END LOOP;
END $$;
