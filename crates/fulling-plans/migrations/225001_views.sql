CREATE TABLE fp_boards(tenant text,id text,body jsonb NOT NULL, PRIMARY KEY(tenant,id));
CREATE TABLE fp_flows(tenant text,id text,plan text NOT NULL,scope text NOT NULL,guards text[] NOT NULL,due timestamptz NOT NULL DEFAULT date_trunc('minute',clock_timestamp()),state text NOT NULL DEFAULT 'active',latest timestamptz, PRIMARY KEY(tenant,id), UNIQUE(tenant,plan));
CREATE INDEX ON fp_flows(tenant,due) WHERE state='active';
CREATE TABLE fp_batches(tenant text,id text,slot timestamptz,snapshot jsonb,rows jsonb,PRIMARY KEY(tenant,id,slot));
DO $$
DECLARE t text;
BEGIN
FOREACH t IN ARRAY ARRAY['fp_boards','fp_flows','fp_batches'] LOOP
 EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY',t);
 EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY',t);
 EXECUTE format('CREATE POLICY scoped ON %I USING(tenant=nullif(current_setting(''app.tenant_id'',true),''''))',t);
END LOOP;
END $$;
