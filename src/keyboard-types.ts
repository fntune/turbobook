export type KeyCode =
	| {type: 'char'; char: string}
	| {type: 'enter'}
	| {type: 'esc'}
	| {type: 'backspace'}
	| {type: 'delete'}
	| {type: 'tab'}
	| {type: 'arrow'; direction: 'up' | 'down' | 'left' | 'right'}
	| {type: 'page'; direction: 'up' | 'down'};

export type KeyEvent = {
	code: KeyCode;
	ctrl: boolean;
	shift: boolean;
	alt: boolean;
};
