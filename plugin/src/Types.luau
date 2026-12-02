-- General structs

export type Ref = buffer
export type ClassName = string

export type Properties = {
	[string]: any,
}

export type Meta = {
	keepUnknowns: boolean,
	meshSource: string?,
}

-- Snapshots

export type Snapshot = {
	id: Ref,
	meta: Meta,
	name: string,
	class: ClassName,
	properties: Properties,
	children: { Snapshot },
}

export type AddedSnapshot = {
	id: Ref,
	meta: Meta,
	parent: Ref,
	name: string,
	class: ClassName,
	properties: Properties,
	children: { Snapshot },
}

export type UpdatedSnapshot = {
	id: Ref,
	meta: Meta?,
	name: string?,
	class: ClassName?,
	properties: Properties?,
}

-- Other structs

export type WatcherEvent = {
	kind: "Added" | "Removed" | "Changed",
	instance: Instance,
	property: string?,
}

export type Changes = {
	additions: { AddedSnapshot },
	updates: { UpdatedSnapshot },
	removals: { Ref | Instance },
}

export type PluginTarget = {
	host: string,
	port: number,
	nonce: number,
	placeIds: { number }?,
	gameId: number?,
	placeName: string?,
	fromPort: number?,
	force: boolean?,
}

export type Project = {
	name: string,
	version: string,
	gameId: number?,
	placeIds: { number },
	rootRefs: { Ref },
	scriptsOnly: boolean?,
	occupied: boolean?,
	connectedClient: string?,
	redirectOnly: boolean?,
	pluginTarget: PluginTarget?,
}

export type DiscoveredServer = {
	port: number,
	name: string,
	placeIds: { number },
	gameId: number?,
	scriptsOnly: boolean?,
	occupied: boolean?,
	connectedClient: string?,
	isBoundMatch: boolean,
	isBoundMismatch: boolean?,
	isNameMatch: boolean?,
	label: string,
}

export type SyncLogEntry = {
	time: string,
	dir: string,
	text: string,
}

-- Messages

export type Message =
	SyncChanges
	| SyncDetails
	| ExecuteCode
	| Disconnect
	| DiffRequest
	| PullRequest
	| PullInstanceRequest
	| SavePlaceRequest
	| InspectFileRequest
	| SyncAckRequest
	| CompileCheckRequest
	| VerifySyncRequest
	| SwitchServer
export type MessageKind =
	"SyncChanges"
	| "SyncDetails"
	| "ExecuteCode"
	| "Disconnect"
	| "DiffRequest"
	| "PullRequest"
	| "PullInstanceRequest"
	| "SavePlaceRequest"
	| "InspectFileRequest"
	| "SyncAckRequest"
	| "CompileCheckRequest"
	| "VerifySyncRequest"
	| "SwitchServer"

export type SyncChanges = {
	SyncChanges: Changes,
}

export type SyncDetails = {
	SyncDetails: Project,
}

export type ExecuteCode = {
	code: string,
	requestId: string?,
	mode: string?,
}

export type DiffRequest = {
	requestId: string,
	scriptsOnly: boolean?,
}

export type PullRequest = {
	requestId: string,
	scriptsOnly: boolean?,
	dryRun: boolean?,
}

export type PullInstanceRequest = {
	requestId: string,
	instancePath: string,
}

export type SavePlaceRequest = {
	requestId: string,
	notes: string?,
}

export type InspectFileRequest = {
	requestId: string,
	instanceId: Ref,
}

export type SyncAckRequest = {
	requestId: string,
}

export type CompileCheckScript = {
	file: string,
	source: string,
}

export type CompileCheckRequest = {
	requestId: string,
	scripts: { CompileCheckScript },
}

export type VerifySyncEntry = {
	id: Ref,
	file: string,
	path: string,
	diskHash: string,
}

export type VerifySyncRequest = {
	requestId: string,
	scripts: { VerifySyncEntry },
	validate: boolean?,
}

export type Disconnect = {
	message: string,
}

export type SwitchServer = {
	host: string,
	port: number,
	nonce: number,
	placeIds: { number }?,
	gameId: number?,
	placeName: string?,
	fromPort: number?,
	force: boolean?,
}

return nil
