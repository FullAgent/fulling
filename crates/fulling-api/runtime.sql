GRANT SELECT, INSERT ON api_policy_keys TO fulling_runtime;
GRANT SELECT ON fj_jobs, fj_versions, fj_rows, fj_pages TO fulling_runtime;
GRANT SELECT, INSERT ON fj_requests TO fulling_runtime;
GRANT INSERT ON fj_pages TO fulling_runtime;
GRANT UPDATE(state, lease_until) ON fj_jobs TO fulling_runtime;
GRANT SELECT ON auth_chain, fi_domains, fi_sources TO fulling_runtime;
GRANT SELECT, INSERT ON fi_inputs, fi_versions, fi_reviews, fi_overrides TO fulling_runtime;
GRANT INSERT, UPDATE(attempt,progress,result,error,resource) ON fj_jobs TO fulling_runtime;
