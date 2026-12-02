# PLAYR-6: Findings of the radio tests

Status: To do (waiting for a decision)

- Privacy: a redirect from a station without https is followed to another unencrypted address (`src/privacy.rs`). Red test: `a_station_without_https_that_leads_elsewhere_is_not_followed_there_unencrypted` in `tests/via.rs`.
- "Japan Hits" is listed twice in K-Pop & J-Pop. Red test in `tests/radio_catalog.rs`.
- 60 of 833 stations do not play under "Encrypted connections only": 47 play only unencrypted, 13 not at all (11 of them Polish).
