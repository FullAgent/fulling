-- Run as migration owner after replacing fulling_runtime with the runtime role.
GRANT EXECUTE ON FUNCTION auth_lookup_token(bytea,text,text) TO fulling_runtime;
GRANT SELECT (tenant_id,id,issuer,audience,expires_at,revoked) ON auth_credentials TO fulling_runtime;
GRANT SELECT, UPDATE(lock_marker) ON auth_tenants TO fulling_runtime;
GRANT SELECT ON auth_principals TO fulling_runtime;
GRANT SELECT, INSERT, UPDATE(scope_revision) ON auth_scopes TO fulling_runtime;
GRANT SELECT, INSERT, DELETE ON auth_policies TO fulling_runtime;
GRANT INSERT ON auth_audit TO fulling_runtime;
GRANT SELECT ON auth_future, auth_origin, auth_original_version TO fulling_runtime;
-- Only required for the trusted queue consumer. Omit on an HTTP-only role.
GRANT SELECT ON auth_chain TO fulling_runtime;
