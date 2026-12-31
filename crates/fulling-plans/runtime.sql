GRANT SELECT, UPDATE(marker) ON fp_sources,fp_people TO fulling_runtime;
GRANT SELECT, UPDATE(version,region) ON fp_targets TO fulling_runtime;
GRANT INSERT ON fp_history TO fulling_runtime;
GRANT SELECT, INSERT, UPDATE(body) ON fp_plans TO fulling_runtime;
GRANT SELECT, INSERT ON fp_keys TO fulling_runtime;
GRANT SELECT, INSERT, UPDATE(body) ON fp_boards TO fulling_runtime;
GRANT SELECT, INSERT, UPDATE(due,state,latest) ON fp_flows TO fulling_runtime;
GRANT SELECT, INSERT ON fp_batches TO fulling_runtime;
GRANT SELECT, INSERT, UPDATE(status,tokens) ON fp_calls TO fulling_runtime;
