CREATE TABLE search_heads (
 tenant_id text NOT NULL, resource_id text NOT NULL, domain_id text NOT NULL,
 version bigint NOT NULL CHECK(version>0), fingerprint bytea NOT NULL,
 active boolean NOT NULL DEFAULT true, PRIMARY KEY(tenant_id, resource_id)
);
CREATE TABLE search_sources (
 tenant_id text NOT NULL, resource_id text NOT NULL, version bigint NOT NULL,
 evidence_id text NOT NULL, locator jsonb NOT NULL, body text NOT NULL,
 PRIMARY KEY(tenant_id,evidence_id),
 FOREIGN KEY(tenant_id,resource_id) REFERENCES search_heads,
 UNIQUE(tenant_id,resource_id,version,locator)
);
ALTER TABLE search_heads ENABLE ROW LEVEL SECURITY;
ALTER TABLE search_sources ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant ON search_heads USING (tenant_id=current_setting('app.tenant_id',true));
CREATE POLICY tenant ON search_sources USING (tenant_id=current_setting('app.tenant_id',true));
ALTER TABLE search_heads ADD COLUMN connection_id text;
