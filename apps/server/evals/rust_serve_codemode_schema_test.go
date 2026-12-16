//go:build unix

package evals

import (
	"fmt"
	"testing"
)

// TestRustServeCodemodeSchemas compares how a nested call's arguments are checked and reported for schemas that use
// a reference beside other keywords, unevaluatedProperties and unevaluatedItems, and patterns that use ECMAScript's
// digit, word, space and boundary classes and its dot, and for the order a Received arguments block lists
// numeric-looking keys in.
func TestRustServeCodemodeSchemas(t *testing.T) {
	codemodeRun(t, codemodeConfig{cases: []codemodeCase{
		{"s-sib-ok", "try { return JSON.stringify(await tools.docs__sibs({a: 7, b: 'ab', c: 'x'})); } catch (e) { return 'caught ' + e.message; }"},
		{"s-sib-min", "try { return JSON.stringify(await tools.docs__sibs({a: 3})); } catch (e) { return 'caught ' + e.message; }"},
		{"s-sib-len", "try { return JSON.stringify(await tools.docs__sibs({b: 'abc'})); } catch (e) { return 'caught ' + e.message; }"},
		{"s-sib-type", "try { return JSON.stringify(await tools.docs__sibs({c: 5})); } catch (e) { return 'caught ' + e.message; }"},
		{"s-sib-conv", "try { return JSON.stringify(await tools.docs__sibs({a: '9', b: 12})); } catch (e) { return 'caught ' + e.message; }"},
		{"s-sib-both", "try { return JSON.stringify(await tools.docs__sibs({a: 'x', b: 'abcd', c: 1.5})); } catch (e) { return 'caught ' + e.message; }"},
		{"s-sib-missing", "try { return JSON.stringify(await tools.docs__sibs({d: 1})); } catch (e) { return 'caught ' + e.message; }"},
		{"u-p-ok", "try { return JSON.stringify(await tools.docs__uneval({p: {x: 1}})); } catch (e) { return 'caught ' + e.message; }"},
		{"u-p-extra", "try { return JSON.stringify(await tools.docs__uneval({p: {x: 1, y: 2, z: 3}})); } catch (e) { return 'caught ' + e.message; }"},
		{"u-q", "try { return JSON.stringify(await tools.docs__uneval({q: {k: 'a', m: 1, n: 'bad'}})); } catch (e) { return 'caught ' + e.message; }"},
		{"u-r", "try { return JSON.stringify(await tools.docs__uneval({r: ['a', 1, 2]})); } catch (e) { return 'caught ' + e.message; }"},
		{"u-s", "try { return JSON.stringify(await tools.docs__uneval({s: {a: 1, c: 2}})); } catch (e) { return 'caught ' + e.message; }"},
		{"u-s-ok", "try { return JSON.stringify(await tools.docs__uneval({s: {a: 1, b: 2}})); } catch (e) { return 'caught ' + e.message; }"},
		{"u-t", "try { return JSON.stringify(await tools.docs__uneval({t: {id: 1, extra: 'e', more: 1}})); } catch (e) { return 'caught ' + e.message; }"},
		{"u-t-bad", "try { return JSON.stringify(await tools.docs__uneval({t: {id: 'x', extra: 'e', more: 1}})); } catch (e) { return 'caught ' + e.message; }"},
		{"u-u", "try { return JSON.stringify(await tools.docs__uneval({u: {k: 1, z: 2, y: 3}})); } catch (e) { return 'caught ' + e.message; }"},
		{"u-u2", "try { return JSON.stringify(await tools.docs__uneval({u: {k: 2, z: 2}})); } catch (e) { return 'caught ' + e.message; }"},
		{"u-v", "try { return JSON.stringify(await tools.docs__uneval({v: [1, 'a', 2, 'b']})); } catch (e) { return 'caught ' + e.message; }"},
		{"u-w", "try { return JSON.stringify(await tools.docs__uneval({w: ['a', 1, 'x']})); } catch (e) { return 'caught ' + e.message; }"},
		{"p-digits", "try { return JSON.stringify(await tools.docs__pat({digits: '\\u0663\\u0664'})); } catch (e) { return 'caught ' + e.message; }"},
		{"p-digits-ok", "try { return JSON.stringify(await tools.docs__pat({digits: '123'})); } catch (e) { return 'caught ' + e.message; }"},
		{"p-word", "try { return JSON.stringify(await tools.docs__pat({word: 'ñandú'})); } catch (e) { return 'caught ' + e.message; }"},
		{"p-word-ok", "try { return JSON.stringify(await tools.docs__pat({word: 'ab_9'})); } catch (e) { return 'caught ' + e.message; }"},
		{"p-space", "try { return JSON.stringify(await tools.docs__pat({space: 'a\\u00a0b'})); } catch (e) { return 'caught ' + e.message; }"},
		{"p-space-ok", "try { return JSON.stringify(await tools.docs__pat({space: 'a\\u2003b'})); } catch (e) { return 'caught ' + e.message; }"},
		{"p-edge", "try { return JSON.stringify(await tools.docs__pat({edge: 'xfoo foo'})); } catch (e) { return 'caught ' + e.message; }"},
		{"p-edge-uni", "try { return JSON.stringify(await tools.docs__pat({edge: 'éfoo'})); } catch (e) { return 'caught ' + e.message; }"},
		{"p-dot", "try { return JSON.stringify(await tools.docs__pat({dot: 'a\\u2028b'})); } catch (e) { return 'caught ' + e.message; }"},
		{"p-dot-cr", "try { return JSON.stringify(await tools.docs__pat({dot: 'a\\rb'})); } catch (e) { return 'caught ' + e.message; }"},
		{"p-notdigit", "try { return JSON.stringify(await tools.docs__pat({notdigit: '\\u0663x'})); } catch (e) { return 'caught ' + e.message; }"},
		{"p-notword", "try { return JSON.stringify(await tools.docs__pat({notword: 'é!'})); } catch (e) { return 'caught ' + e.message; }"},
		{"p-notspace", "try { return JSON.stringify(await tools.docs__pat({notspace: 'a\\u00a0b'})); } catch (e) { return 'caught ' + e.message; }"},
		{"p-class", "try { return JSON.stringify(await tools.docs__pat({klass: '1 \\u00a0\\u0663'})); } catch (e) { return 'caught ' + e.message; }"},
		{"p-fold", "try { return JSON.stringify(await tools.docs__pat({fold: '\\u212a'})); } catch (e) { return 'caught ' + e.message; }"},
		{"t-0", "const r = await searchTools('東京'); return r.map(x => x.name);"},
		{"t-1", "const r = await searchTools('東京タワー'); return r.map(x => x.name);"},
		{"t-2", "const r = await searchTools('北京大学'); return r.map(x => x.name);"},
		{"t-3", "const r = await searchTools('学生'); return r.map(x => x.name);"},
		{"t-4", "const r = await searchTools('高さ'); return r.map(x => x.name);"},
		{"t-5", "const r = await searchTools('한국어'); return r.map(x => x.name);"},
		{"t-6", "const r = await searchTools('ประเทศ'); return r.map(x => x.name);"},
		{"t-7", "const r = await searchTools('ภาษาไทย'); return r.map(x => x.name);"},
		{"t-8", "const r = await searchTools('สวัสดี'); return r.map(x => x.name);"},
		{"t-9", "const r = await searchTools('ភាសា'); return r.map(x => x.name);"},
		{"t-10", "const r = await searchTools('မြန်မာ'); return r.map(x => x.name);"},
		{"t-11", "const r = await searchTools('ກາດາ'); return r.map(x => x.name);"},
		{"k-order", "try { return JSON.stringify(await tools.docs__sum({b: 'x', '10': 1, '2': 2, a: 3, '01': 4})); } catch (e) { return 'caught ' + e.message; }"},
		{"k-order-nested", "try { return JSON.stringify(await tools.docs__sum({a: {z: 1, '3': 2, '1': 3, y: 4}, b: 'x'})); } catch (e) { return 'caught ' + e.message; }"},
	}, server: func(t *testing.T, python, fixture, logPath string) string {
		return fmt.Sprintf(`{"name":"docs","command":%q,"args":[%q,"stdio",%q]}`, python, fixture, logPath)
	}})
}
