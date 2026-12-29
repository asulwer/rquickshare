// Additional terms apply to parts of this file: see ADDITIONAL-TERMS.md.

import { Visibility } from '@martichou/core_lib/bindings/Visibility';
import { TauriVM } from './helper/ParamsHelper';
import { autostartKey, clipboardAutosyncKey, debugLevelKey, DisplayedItem, downloadPathKey, nearbyAlertsKey, numberToVisibility, realcloseKey, startminimizedKey, stateToDisplay, visibilityKey, visibilityToNumber } from './types';
import { SendInfo } from '@martichou/core_lib/bindings/SendInfo';
import { ChannelMessage } from '@martichou/core_lib/bindings/ChannelMessage';
import { ChannelAction } from '@martichou/core_lib/bindings/ChannelAction';
import { checksForUpdates, displayVersion, isNewerVersion, isReleaseBuild } from './version';

// Not `_`-prefixed: setup() exposes this on the component, and Vue reserves the
// `_` and `$` prefixes for its internals (it warns and skips them).
function computeDisplayedItems(vm: TauriVM): Array<DisplayedItem> {
	const ndisplayed = new Array<DisplayedItem>();

	vm.endpointsInfo.forEach((el) => {
		const idx = ndisplayed.findIndex((nel) => el.id == nel.id);
		if (idx !== -1) return;

		ndisplayed.push({
			id: el.id,
			name: el.name ?? 'Unknown',
			deviceType: el.rtype ?? 'Unknown',
			endpoint: true,
		})
	});

	vm.requests.filter((el) => stateToDisplay.includes(el.state ?? 'Initial')).forEach((el) => {
		const idx = ndisplayed.findIndex((nel) => el.id == nel.id);
		const elem: DisplayedItem = {
			id: el.id,
			name: el.meta?.source?.name ?? 'Unknown',
			deviceType: el.meta?.source?.device_type ?? 'Unknown',
			endpoint: false,

			state: el.state ?? undefined,
			transferType: el.rtype ?? undefined,
			pin_code: el.meta?.pin_code ?? undefined,
			destination: el.meta?.destination ?? undefined,
			error: el.meta?.error ?? undefined,
			files: el.meta?.files ?? undefined,
			text_description: el.meta?.text_description ?? undefined,
			text_payload: el.meta?.text_payload ?? undefined,
			text_type: el.meta?.text_type ?? undefined,
			ack_bytes: (el.meta?.ack_bytes as number | undefined) ?? undefined,
			total_bytes: (el.meta?.total_bytes as number | undefined) ?? undefined,
		};

		if (idx !== -1) {
			ndisplayed.splice(idx, 1, elem);
		} else {
			ndisplayed.push(elem)
		}
	});

	return ndisplayed;
}

// Store what the backend granted, not what was asked: the Flatpak's portal
// can refuse (#119).
async function setAutoStart(vm: TauriVM, autostart: boolean) {
	const granted = await vm.invoke('set_autostart', { enabled: autostart }) as boolean;

	await vm.store.set(autostartKey, granted);
	await vm.store.save();
	vm.autostart = granted;
}

// Runs at every launch, so a refusal made since in the desktop's app settings
// turns the switch off too. On by default.
async function applyAutoStart(vm: TauriVM) {
	vm.autostart = await vm.store.get(autostartKey) ?? true;
	await setAutoStart(vm, vm.autostart);
}

async function setRealClose(vm: TauriVM, realclose: boolean) {
	await vm.store.set(realcloseKey, realclose);
	await vm.store.save();
	vm.realclose = realclose;
}

async function getRealclose(vm: TauriVM) {
	vm.realclose = await vm.store.get(realcloseKey) ?? false;
}

async function setStartMinimized(vm: TauriVM, startminimized: boolean) {
	await vm.store.set(startminimizedKey, startminimized);
	await vm.store.save();
	vm.startminimized = startminimized;
}

async function getStartMinimized(vm: TauriVM) {
	vm.startminimized = await vm.store.get(startminimizedKey) ?? false;
}

async function setNearbyAlerts(vm: TauriVM, nearbyAlerts: boolean) {
	await vm.invoke('change_nearby_alerts', { message: nearbyAlerts });
	await vm.store.set(nearbyAlertsKey, nearbyAlerts);
	await vm.store.save();
	vm.nearbyAlerts = nearbyAlerts;
}

async function getNearbyAlerts(vm: TauriVM) {
	vm.nearbyAlerts = await vm.store.get(nearbyAlertsKey) ?? true;
}

async function setClipboardAutosync(vm: TauriVM, clipboardAutosync: boolean) {
	await vm.store.set(clipboardAutosyncKey, clipboardAutosync);
	await vm.store.save();
	vm.clipboardAutosync = clipboardAutosync;
}

async function setLoggingLevel(vm: TauriVM, level: string) {
	// Applies to the running app immediately, and is persisted so the next
	// launch (including one started at boot, which can't be given RQS_LOG)
	// starts at this level.
	await vm.invoke('change_logging_level', { message: level });
	await vm.store.set(debugLevelKey, level);
	await vm.store.save();
	vm.debugLevel = level;
}

async function getLoggingLevel(vm: TauriVM) {
	vm.debugLevel = await vm.store.get(debugLevelKey) ?? 'info';
}

async function getClipboardAutosync(vm: TauriVM) {
	vm.clipboardAutosync = await vm.store.get(clipboardAutosyncKey) ?? false;
}

async function setVisibility(vm: TauriVM, visibility: Visibility) {
	await vm.invoke('change_visibility', { message: visibility });
	await vm.store.set(visibilityKey, visibilityToNumber[visibility]);
	await vm.store.save();
	vm.visibility = visibility;
}

async function getVisibility(vm: TauriVM) {
	vm.visibility = numberToVisibility[(await vm.store.get(visibilityKey) ?? 0) as number];
}

async function invertVisibility(vm: TauriVM) {
	if (vm.visibility === 'Temporarily') {
		return;
	}

	if (vm.visibility === 'Visible') {
		return await vm.setVisibility(vm, 'Invisible');
	}

	return await vm.setVisibility(vm, 'Visible');
}

async function clearSending(vm: TauriVM, ) {
	await vm.invoke('stop_discovery');
	vm.outboundPayload = undefined;
	vm.discoveryRunning = false;
	vm.endpointsInfo = [];
	vm.qrSvg = undefined;
	vm.qrAutoSent = false;
}

async function removeRequest(vm: TauriVM, id: string) {
	const idx = vm.requests.findIndex((el) => el.id === id);

	if (idx !== -1) {
		vm.requests.splice(idx, 1);
	}

	// The backend keeps transfers for a window created later; forget this one
	// there too, or reopening the window brings the card back.
	await vm.invoke('forget_transfer', { id });
}

// Throws rather than returning quietly: both of these are reachable by clicking
// a device card, and a click that does nothing at all reads as the app being
// broken. The caller turns the message into a toast.
async function sendInfo(vm: TauriVM, eid: string) {
	if (vm.outboundPayload === undefined) {
		throw new Error("Pick a file or paste some text first");
	}

	const ei = vm.endpointsInfo.find((el) => el.id === eid);
	if (!ei || !ei.ip || !ei.port) {
		throw new Error("That device just went away - wait for it to show up again");
	}

	const msg: SendInfo = {
		id: ei.id,
		name: ei.name ?? 'Unknown',
		addr: ei.ip + ":" + ei.port,
		ob: vm.outboundPayload,
	};

	await vm.invoke('send_payload', { message: msg });
}

async function sendCmd(vm: TauriVM, id: string, action: ChannelAction) {
	const cm: ChannelMessage = {
		id: id,
		direction: 'FrontToLib',
		action: action,
		meta: null,
		state: null,
		rtype: null,
	};
	console.log("js2rs:", cm);

	await vm.invoke('send_to_rs', { message: cm });
}

function getProgress(item: DisplayedItem): string {
	const value = item.ack_bytes! / item.total_bytes! * 100;
	return `--progress: ${value}`;
}

async function setDownloadPath(vm: TauriVM, dest: string) {
	await vm.invoke('change_download_path', { message: dest });
	await vm.store.set(downloadPathKey, dest);
	await vm.store.save();
	vm.downloadPath = dest;
}

// Renaming is persisted by the Rust command, not here: the name is trimmed and
// clamped to the 255 bytes the wire format allows, and doing that in one place
// keeps the stored, advertised and displayed names in step. The command hands
// back the effective name, which is what the header shows.
async function setDeviceName(vm: TauriVM, name: string | undefined) {
	const trimmed = name?.trim();
	const override = trimmed ? trimmed : undefined;

	vm.hostname = await vm.invoke('change_device_name', { name: override ?? null }) as string;
	vm.deviceNameOverride = override;
}

async function getDeviceName(vm: TauriVM) {
	vm.hostname = await vm.invoke('get_advertised_name') as string;
	vm.deviceNameOverride = await vm.invoke('get_device_name_override') as string | undefined ?? undefined;
	vm.hostnameDefault = await vm.invoke('get_hostname') as string;
}

async function getDownloadPath(vm: TauriVM) {
	vm.downloadPath = await vm.store.get(downloadPathKey) ?? undefined;
}

async function getLatestVersion(vm: TauriVM) {
	// A build that isn't a release has no release to be behind, and a Flatpak
	// gets its updates from Flathub.
	if (!vm.version || !isReleaseBuild(vm.version)) return;
	if (!checksForUpdates(vm.version, await vm.invoke('is_flatpak') as boolean)) return;
	try {
		const response = await fetch('https://api.github.com/repos/asulwer/rquickshare/releases/latest');
		if (!response.ok) {
			throw new Error(`Error: ${response.status} ${response.statusText}`);
		}
		const data = await response.json();
		const new_version = data.tag_name.substring(1);
		console.log(`Latest version: ${vm.version} vs ${new_version}`);

		if (isNewerVersion(new_version, vm.version)) {
			vm.new_version = new_version;
		}
	} catch (err) {
		console.error(err);
	}
}

// Default export
export const utils = {
	computeDisplayedItems,
	setAutoStart,
	applyAutoStart,
	setRealClose,
	getRealclose,
	setVisibility,
	getVisibility,
	invertVisibility,
	setLoggingLevel,
	getLoggingLevel,
	clearSending,
	removeRequest,
	sendInfo,
	sendCmd,
	getProgress,
	setDownloadPath,
	getDownloadPath,
	setDeviceName,
	getDeviceName,
	getLatestVersion,
	displayVersion,
	setStartMinimized,
	getStartMinimized,
	setNearbyAlerts,
	getNearbyAlerts,
	setClipboardAutosync,
	getClipboardAutosync
};
export type UtilsType = typeof utils;