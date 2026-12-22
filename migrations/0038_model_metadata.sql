-- Token limits that the operator sets on a Model. The model list reports
-- them. NULL: not set.
ALTER TABLE models ADD COLUMN context_tokens INTEGER;
ALTER TABLE models ADD COLUMN max_output_tokens INTEGER;
