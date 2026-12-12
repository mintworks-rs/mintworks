// SPDX-License-Identifier: MIT-0
import tailwindcss from '@tailwindcss/postcss'
import esbuild from 'esbuild'
import stylePlugin from 'esbuild-style-plugin'
import { rmSync } from 'fs'
import { mkdir, readFile, writeFile } from 'fs/promises'
import path from 'path'
import { fileURLToPath } from 'url'

const rootDir = path.dirname(fileURLToPath(import.meta.url))
const distDir = path.join(rootDir, 'dist')
const isProd = process.env.NODE_ENV === 'production'
// Dev stays flat: `watch` rewrites files in place, which an immutable cache would pin.
const assets = isProd ? `assets-${Date.now().toString(36)}` : ''

// Wiped first: without it a dev build's full-source app.js.map survived beside the
// next production app.js, and ServeDir published the whole source at /app.js.map.
rmSync(distDir, { recursive: true, force: true })
await mkdir(distDir, { recursive: true })
// index.html points at `assets-<build id>/`, served immutable (`spa` in bin/mintworks/src/app.rs).
// Written once per invocation, so `watch` misses edits to it: restart the watcher.
const html = await readFile(path.join(rootDir, 'src/index.html'), 'utf8')
await writeFile(
	path.join(distDir, 'index.html'),
	assets ? html.replaceAll('"/app.', `"/${assets}/app.`) : html
)

// Two entry points: the app, and the PoW solver, which runs as a classic Worker
// and therefore needs its own bundle at the stable URL `POW_WORKER_URL` names.
const ctx = await esbuild.context({
	entryPoints: [
		{ in: 'src/app.tsx', out: assets ? `${assets}/app` : 'app' },
		{ in: '../../../js/client/src/pow/worker.ts', out: 'pow.worker' }
	],
	bundle: true,
	minify: isProd,
	format: 'iife',
	outdir: 'dist',
	sourcemap: !isProd,
	target: ['es2021'],
	define: {
		'process.env.NODE_ENV': JSON.stringify(isProd ? 'production' : 'development')
	},
	alias: {
		'~': path.join(rootDir, 'src')
	},
	plugins: [stylePlugin({ postcss: { plugins: [tailwindcss] } })],
	loader: { '.svg': 'dataurl', '.png': 'dataurl' },
	resolveExtensions: ['.tsx', '.ts', '.jsx', '.js', '.css'],
	logLevel: 'info'
})

if (process.argv[2] === 'watch') {
	await ctx.watch()
	console.log('Watching for changes...')
} else {
	await ctx.rebuild()
	await ctx.dispose()
	console.log('Build complete')
}
