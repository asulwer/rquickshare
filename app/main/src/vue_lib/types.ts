import { State } from '@martichou/core_lib/bindings/State';
import { DeviceType } from '@martichou/core_lib/bindings/DeviceType';
import { TransferType } from '@martichou/core_lib/bindings/TransferType';
import { Visibility } from '@martichou/core_lib/bindings/Visibility';

export interface DisplayedItem {
	id: string,
	name: string,
	deviceType: DeviceType,
	endpoint: boolean,

	state?: State,
	// Direction of the transfer, so the UI can say "Sent" vs "Received".
	transferType?: TransferType,
	pin_code?: string,
	files?: string[],
	text_description?: string,
	text_payload?: string,
	text_type?: string,
	destination?: string,
	// Why it failed, when the backend knows.
	error?: string,
	total_bytes?: number,
	ack_bytes?: number,
}

export const visibilityToNumber: { [key in Visibility]: number } = {
	'Visible': 0,
	'Invisible': 1,
	'Temporarily': 2,
};

export const numberToVisibility: { [key: number]: Visibility } = {
	0: "Visible",
	1: "Invisible",
	2: "Temporarily",
};

export const autostartKey = "autostart";
export const realcloseKey = "realclose";
export const startminimizedKey = "startminimized";
export const nearbyAlertsKey = "nearby_alerts";
export const experimentalNoteDismissedKey = "bluez_experimental_note_dismissed";
export const clipboardAutosyncKey = "clipboard_autosync";
export const visibilityKey = "visibility";
export const downloadPathKey = "download_path";
// Read by the Rust side at startup (store.rs::get_logging_level).
export const debugLevelKey = "debug_level";

export const loggingLevels = ["error", "warn", "info", "debug", "trace"];
export const stateToDisplay: Array<Partial<State>> = ["ReceivedPairedKeyResult", "WaitingForUserConsent", "ReceivingFiles", "Disconnected",
	"Finished", "SentIntroduction", "SendingFiles", "Cancelled", "Rejected"]

export interface Toast {
	id: number;
	type: ToastType;
	message: string;
}

export enum ToastType {
	Success = "SUCCESS",
	Error = "ERROR",
	Info = "INFO",
}