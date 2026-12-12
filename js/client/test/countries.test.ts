// SPDX-License-Identifier: MPL-2.0
import { describe, expect, it } from 'vitest'

import { countryOptions, filterCountries, ISO_COUNTRIES } from '../src/countries'

const codes = (xs: { code: string }[]) => xs.map((c) => c.code)

describe('countryOptions', () => {
	const hu = countryOptions('hu', 'HU')
	const en = countryOptions('en', 'HU')

	it('lists every code, `first` on top, names in the locale', () => {
		expect(hu).toHaveLength(ISO_COUNTRIES.length)
		expect(hu[0]?.code).toBe('HU')
		expect(en[0]?.code).toBe('HU')
		expect(hu[0]?.name).toBe('Magyarország')
	})

	it('sorts the rest by name', () => {
		expect(en[1]!.name.localeCompare(en[2]!.name)).toBeLessThan(0)
	})

	it('without `first` sorts purely by name', () => {
		const all = countryOptions('en')
		const names = all.map((c) => c.name)
		expect(names).toEqual([...names].sort((a, b) => a.localeCompare(b, 'en')))
	})
})

describe('filterCountries', () => {
	const hu = countryOptions('hu', 'HU')
	const en = countryOptions('en', 'HU')

	it.each([
		[hu, 'magyar', 'HU'],
		[en, 'germ', 'DE'],
		[hu, 'NEMET', 'DE'],
		[en, 'hu', 'HU']
	])('finds the match (%#)', (items, q, code) => {
		expect(codes(filterCountries(items, q))).toContain(code)
	})

	it('keeps everything on a blank query, nothing on no match', () => {
		expect(filterCountries(en, '  ')).toHaveLength(en.length)
		expect(filterCountries(en, 'zzzz')).toHaveLength(0)
	})
})
