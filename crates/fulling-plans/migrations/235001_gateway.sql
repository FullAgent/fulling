CREATE TABLE fp_calls(tenant text, draft text, request_id uuid NOT NULL, units bigint NOT NULL,
 status text NOT NULL DEFAULT 'reserved', tokens bigint, created_at timestamptz DEFAULT now(), PRIMARY KEY(tenant,draft));
ALTER TABLE fp_calls ENABLE ROW LEVEL SECURITY;
ALTER TABLE fp_calls FORCE ROW LEVEL SECURITY;
CREATE POLICY scoped ON fp_calls USING(tenant=nullif(current_setting('app.tenant_id',true),''));
