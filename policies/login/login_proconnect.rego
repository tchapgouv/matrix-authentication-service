# :tchap: Reject password login/recovery for ProConnect-only email domains.
package login

import rego.v1

# Domains provided as dynamic policy data (admin API: POST /api/admin/v1/policy-data):
#   data.login_proconnect_only_domains: list of regexes matched (unanchored)
#   against the lowercased email domain. Anchored ^...$ patterns are recommended.

# METADATA
# schemas:
#   - input: schema["register_proconnect_only_input"]
# entrypoint: true
default proconnect_only := false

proconnect_only if {
	parts := split(input.email, "@")
	count(parts) == 2
	domain := lower(parts[1])
	some pattern in data.login_proconnect_only_domains
	regex.match(pattern, domain)
}
