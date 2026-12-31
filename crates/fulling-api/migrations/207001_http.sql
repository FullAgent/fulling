CREATE TABLE api_policy_keys (
 tenant text NOT NULL, actor text NOT NULL, route text NOT NULL, key_hash bytea NOT NULL,
 body_hash bytea NOT NULL, response jsonb NOT NULL,
 PRIMARY KEY(tenant, actor, route, key_hash)
);
ALTER TABLE api_policy_keys ENABLE ROW LEVEL SECURITY;
ALTER TABLE api_policy_keys FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_only ON api_policy_keys USING (tenant=nullif(current_setting('app.tenant_id',true),''));
