# :tchap: Tests for the ProConnect-only login policy.
package login_test

import data.login
import rego.v1

test_proconnect_only_matches_domain if {
	login.proconnect_only with input as {"email": "Jean.Dupont@ac-versailles.fr"}
		with data.login_proconnect_only_domains as [`^ac-versailles\.fr$`]
}

test_proconnect_only_matches_regex if {
	login.proconnect_only with input as {"email": "a@foo.education.fr"}
		with data.login_proconnect_only_domains as [`^.*\.education\.fr$`]
}

test_proconnect_only_no_match if {
	not login.proconnect_only with input as {"email": "Jean.Dupont@notac-versailles.fr"}
		with data.login_proconnect_only_domains as [`^ac-versailles\.fr$`]
}

test_proconnect_only_no_strict_match if {
	not login.proconnect_only with input as {"email": "a@example.com"}
		with data.login_proconnect_only_domains as [`^ac-versailles\.fr$`]
}

test_proconnect_only_empty_list if {
	not login.proconnect_only with input as {"email": "a@ac-versailles.fr"}
		with data.login_proconnect_only_domains as []
}

test_proconnect_only_no_data if {
	not login.proconnect_only with input as {"email": "a@ac-versailles.fr"}
}

test_proconnect_only_invalid_email if {
	not login.proconnect_only with input as {"email": "not-an-email"}
		with data.login_proconnect_only_domains as [`^ac-versailles\.fr$`]
}

test_proconnect_only_mxid_is_harmless if {
	not login.proconnect_only with input as {"email": "@user:ac-versailles.fr"}
		with data.login_proconnect_only_domains as [`^ac-versailles\.fr$`]
}
