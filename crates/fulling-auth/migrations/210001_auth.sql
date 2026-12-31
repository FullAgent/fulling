CREATE TABLE auth_tenants (
 tenant_id text PRIMARY KEY,
 revocation_epoch bigint NOT NULL DEFAULT 0, lock_marker boolean
);
CREATE TABLE auth_principals (
 tenant_id text REFERENCES auth_tenants, principal_id text,
 PRIMARY KEY(tenant_id,principal_id)
);
CREATE TABLE auth_credentials (
 tenant_id text REFERENCES auth_tenants, id uuid, digest bytea UNIQUE NOT NULL,
 issuer text NOT NULL, audience text NOT NULL, expires_at timestamptz NOT NULL,
 revoked boolean NOT NULL DEFAULT false,
 PRIMARY KEY(tenant_id,id)
);
CREATE TABLE auth_chain (
 tenant_id text, credential uuid, position integer, principal_id text NOT NULL,
 PRIMARY KEY(tenant_id,credential,position),
 UNIQUE(tenant_id,credential,principal_id),
 FOREIGN KEY(tenant_id,credential) REFERENCES auth_credentials,
 FOREIGN KEY(tenant_id,principal_id) REFERENCES auth_principals
);
CREATE TABLE auth_scopes (
 tenant_id text, principal_id text, resource_id text, scope_revision bigint NOT NULL DEFAULT 0,
 PRIMARY KEY(tenant_id,principal_id,resource_id),
 FOREIGN KEY(tenant_id,principal_id) REFERENCES auth_principals
);
CREATE TABLE auth_policies (
 tenant_id text, id text, principal_id text NOT NULL, resource_id text NOT NULL,
 policy jsonb NOT NULL, expires_at timestamptz, delegable boolean NOT NULL,
 PRIMARY KEY(tenant_id,id),
 FOREIGN KEY(tenant_id,principal_id,resource_id) REFERENCES auth_scopes
);
CREATE INDEX auth_lookup ON auth_policies(tenant_id,resource_id,principal_id);
CREATE TABLE auth_audit (
 decision_id uuid PRIMARY KEY, recorded_at timestamptz NOT NULL DEFAULT clock_timestamp(),
 request_id uuid NOT NULL, tenant_id text, principal_id text, credential uuid,
 operation text NOT NULL, resource_hash bytea, action text, version jsonb, outcome text NOT NULL
);
CREATE INDEX auth_trace ON auth_audit(request_id);

-- Owner-only lookup until deployment grants EXECUTE to the runtime role.
CREATE FUNCTION auth_lookup_token(bytea,text,text)
RETURNS TABLE(tenant_id text,id uuid,chain text[])
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
 SELECT c.tenant_id,c.id,array_agg(x.principal_id ORDER BY x.position)
 FROM public.auth_credentials c JOIN public.auth_chain x
 ON (c.tenant_id,c.id)=(x.tenant_id,x.credential)
 WHERE c.digest=$1 AND c.issuer=$2 AND c.audience=$3
 AND NOT c.revoked AND c.expires_at>clock_timestamp()
 GROUP BY c.tenant_id,c.id
$$;
REVOKE ALL ON FUNCTION auth_lookup_token(bytea,text,text) FROM PUBLIC;

DO $$
DECLARE t text;
BEGIN
 FOREACH t IN ARRAY ARRAY['auth_credentials','auth_tenants','auth_principals','auth_chain','auth_scopes','auth_policies','auth_audit'] LOOP
 EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY',t);
 EXECUTE format('CREATE POLICY tenant_boundary ON %I USING (tenant_id = nullif(current_setting(''app.tenant_id'',true),''''))',t);
 END LOOP;
END $$;
CREATE POLICY auth_anonymous ON auth_audit FOR INSERT WITH CHECK
 (tenant_id IS NULL AND operation='Authenticate' AND outcome='Unauthenticated');
