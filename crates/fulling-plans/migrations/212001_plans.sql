CREATE TABLE fp_sources(tenant text, resources text[], snapshot jsonb NOT NULL, revision uuid NOT NULL DEFAULT gen_random_uuid(), marker boolean, PRIMARY KEY(tenant,resources));
CREATE TABLE fp_people(tenant text, credential uuid, marker boolean, PRIMARY KEY(tenant,credential));
CREATE TABLE fp_targets(tenant text, resource text, id text, version bigint NOT NULL CHECK(version>0), region text, PRIMARY KEY(tenant,resource,id));
CREATE TABLE fp_history(tenant text, job text, resource text, id text, version bigint NOT NULL, region text, PRIMARY KEY(tenant,job,resource,id));
CREATE TABLE fp_plans(tenant text, id text, body jsonb NOT NULL, PRIMARY KEY(tenant,id));
CREATE TABLE fp_keys(tenant text, actor text, path text, key text, digest text NOT NULL, id text NOT NULL, PRIMARY KEY(tenant,actor,path,key));
DO $$
DECLARE t text;
BEGIN
FOREACH t IN ARRAY ARRAY['fp_sources','fp_people','fp_targets','fp_history','fp_plans','fp_keys'] LOOP
 EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY',t);
 EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY',t);
 EXECUTE format('CREATE POLICY scoped ON %I USING(tenant=nullif(current_setting(''app.tenant_id'',true),''''))',t);
END LOOP;
END $$;
ALTER TABLE fp_sources ADD COLUMN guards text[] NOT NULL DEFAULT '{}';
