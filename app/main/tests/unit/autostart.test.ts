import { test, assert, describe, expect } from 'vitest'
import type { InvokeArgs } from '@tauri-apps/api/core'
import { utils } from '../../src/vue_lib/utils'
import { autostartKey } from '../../src/vue_lib/types'
import type { TauriVM } from '../../src/vue_lib/helper/ParamsHelper'

// Just what setAutoStart and applyAutoStart touch. `grants` stands in for the
// backend: the autostart plugin always does what it's told, while the
// Background portal in a Flatpak can refuse.
// `stored` is undefined on a first launch, before anything was saved.
function fakeVm(stored: boolean | undefined, grants: (enabled: boolean) => boolean) {
	const store = new Map<string, unknown>(stored === undefined ? [] : [[autostartKey, stored]])
	const asked: boolean[] = []

	const vm = {
		autostart: true,
		store: {
			get: async (key: string) => store.get(key),
			set: async (key: string, value: unknown) => { store.set(key, value) },
			save: async () => {},
		},
		invoke: async (cmd: string, args?: InvokeArgs) => {
			assert.equal(cmd, 'set_autostart')
			const enabled = (args as { enabled: boolean }).enabled
			asked.push(enabled)
			return grants(enabled)
		},
	} as unknown as TauriVM

	return { vm, store, asked }
}

describe('autostart', () => {
	test('turning it on keeps it on when granted', async () => {
		const { vm, store } = fakeVm(false, (enabled) => enabled)
		await utils.setAutoStart(vm, true)
		assert.isTrue(vm.autostart)
		assert.isTrue(store.get(autostartKey))
	})

	test('a first launch turns it on', async () => {
		const { vm, asked, store } = fakeVm(undefined, (enabled) => enabled)
		await utils.applyAutoStart(vm)
		assert.deepEqual(asked, [true])
		assert.isTrue(store.get(autostartKey))
	})

	test('each launch reapplies the stored setting', async () => {
		const { vm, asked } = fakeVm(true, (enabled) => enabled)
		await utils.applyAutoStart(vm)
		assert.deepEqual(asked, [true])
		assert.isTrue(vm.autostart)
	})

	test('a refusal made since in the desktop turns the switch off', async () => {
		const { vm, store } = fakeVm(true, () => false)
		await utils.applyAutoStart(vm)
		assert.isFalse(vm.autostart)
		assert.isFalse(store.get(autostartKey))
	})

	test('a failed call keeps the stored setting', async () => {
		const { vm, store } = fakeVm(true, () => { throw new Error('portal unavailable') })
		await expect(utils.applyAutoStart(vm)).rejects.toThrow('portal unavailable')
		assert.isTrue(vm.autostart)
		assert.isTrue(store.get(autostartKey))
	})
})
