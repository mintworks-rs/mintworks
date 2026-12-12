// SPDX-License-Identifier: MPL-2.0
// The country picker's list: ISO 3166-1 alpha-2 codes, names from `Intl.DisplayNames`.

export const ISO_COUNTRIES = (
	'AD AE AF AG AI AL AM AO AQ AR AS AT AU AW AX AZ BA BB BD BE BF BG BH BI BJ BL BM BN BO BQ ' +
	'BR BS BT BV BW BY BZ CA CC CD CF CG CH CI CK CL CM CN CO CR CU CV CW CX CY CZ DE DJ DK DM ' +
	'DO DZ EC EE EG EH ER ES ET FI FJ FK FM FO FR GA GB GD GE GF GG GH GI GL GM GN GP GQ GR GS ' +
	'GT GU GW GY HK HM HN HR HT HU ID IE IL IM IN IO IQ IR IS IT JE JM JO JP KE KG KH KI KM KN ' +
	'KP KR KW KY KZ LA LB LC LI LK LR LS LT LU LV LY MA MC MD ME MF MG MH MK ML MM MN MO MP MQ ' +
	'MR MS MT MU MV MW MX MY MZ NA NC NE NF NG NI NL NO NP NR NU NZ OM PA PE PF PG PH PK PL PM ' +
	'PN PR PS PT PW PY QA RE RO RS RU RW SA SB SC SD SE SG SH SI SJ SK SL SM SN SO SR SS ST SV ' +
	'SX SY SZ TC TD TF TG TH TJ TK TL TM TN TO TR TT TV TW TZ UA UG UM US UY UZ VA VC VE VG VI ' +
	'VN VU WF WS YE YT ZA ZM ZW'
).split(' ')

export interface Country {
	code: string
	name: string
}

/** Every country named in `locale`, `first` (a code) on top, the rest by name. */
export function countryOptions(locale: string, first?: string): Country[] {
	const names = new Intl.DisplayNames([locale], { type: 'region' })
	return ISO_COUNTRIES.map((code) => ({ code, name: names.of(code) ?? code })).sort(
		(a, b) => Number(b.code === first) - Number(a.code === first) || a.name.localeCompare(b.name, locale)
	)
}

const fold = (s: string) => s.normalize('NFD').replace(/\p{M}/gu, '').toLowerCase()

/** Name contains `q`, or the code starts with it; case- and accent-insensitive. */
export function filterCountries(items: Country[], q: string): Country[] {
	const n = fold(q.trim())
	if (n === '') return items
	return items.filter((c) => fold(c.name).includes(n) || c.code.toLowerCase().startsWith(n))
}

// vim: ts=4
