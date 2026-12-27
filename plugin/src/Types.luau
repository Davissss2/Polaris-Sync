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
	liveOnly: boolean?,
	occupied: boolean?,
	connectedClient: string?,
	redirectOnly: boolean?,
	pluginTarget: PluginTarget?,
	initialSyncMode: string?,
	hasBaseline: boolean?,
	requiresInitialPull: boolean?,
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
	| PushInstanceRequest
	| SavePlaceRequest
	| InspectFileRequest
	| SyncAckRequest
	| CompileCheckRequest
	| VerifySyncRequest
	| SwitchServer
	| TreeRequest
	| InspectInstanceRequest
	| GetLogsRequest
	| SearchRequest
	| SetPropsRequest
	| DiagnoseRequest
	| SmokeProbeRequest
	| ResolveAssetsRequest
	| InstallMeshRequest
	| RaycastAuditRequest
	| AabbOverlapRequest
	| ApplyLightingRequest
	| TerrainSplineRequest
export type MessageKind =
	"SyncChanges"
	| "SyncDetails"
	| "ExecuteCode"
	| "Disconnect"
	| "DiffRequest"
	| "PullRequest"
	| "PullInstanceRequest"
	| "PushInstanceRequest"
	| "SavePlaceRequest"
	| "InspectFileRequest"
	| "SyncAckRequest"
	| "CompileCheckRequest"
	| "VerifySyncRequest"
	| "SwitchServer"
	| "TreeRequest"
	| "InspectInstanceRequest"
	| "GetLogsRequest"
	| "SearchRequest"
	| "SetPropsRequest"
	| "DiagnoseRequest"
	| "SmokeProbeRequest"
	| "ResolveAssetsRequest"
	| "InstallMeshRequest"
	| "RaycastAuditRequest"
	| "AabbOverlapRequest"
	| "ApplyLightingRequest"
	| "TerrainSplineRequest"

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
	rollback: boolean?,
	timeoutMs: number?,
}

export type DiffRequest = {
	requestId: string,
	scriptsOnly: boolean?,
	includeVisual: boolean?,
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

export type PushInstanceRequest = {
	requestId: string,
	parentPath: string,
	replace: boolean?,
	nameOverride: string?,
	snapshot: Snapshot,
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

export type TreeRequest = {
	requestId: string,
	path: string?,
	depth: number?,
	classFilter: { string }?,
	maxNodes: number?,
	scriptsOnly: boolean?,
	bounds: boolean?,
}

export type InspectInstanceRequest = {
	requestId: string,
	path: string,
	paths: { string }?,
	properties: { string }?,
	includeSource: boolean?,
	includeChildren: boolean?,
	startLine: number?,
	endLine: number?,
	aroundLine: number?,
	contextLines: number?,
}

export type GetLogsRequest = {
	requestId: string,
	level: string?,
	limit: number?,
	contains: string?,
	clear: boolean?,
	sinceTs: number?,
	includeHistory: boolean?,
}

export type SearchRequest = {
	requestId: string,
	query: string?,
	path: string?,
	classFilter: { string }?,
	tag: string?,
	inSource: boolean?,
	caseSensitive: boolean?,
	maxResults: number?,
}

export type SetPropsRequest = {
	requestId: string,
	path: string?,
	properties: { [string]: any }?,
	attributes: { [string]: any }?,
	tagsAdd: { string }?,
	tagsRemove: { string }?,
	ops: { { [string]: any } }?,
}

export type DiagnoseRequest = {
	requestId: string,
	scope: string?,
	path: string?,
	maxIssues: number?,
}

export type SmokeProbeRequest = {
	requestId: string,
	voidY: number?,
	checkUi: boolean?,
	waitCharacterSec: number?,
	collectLogs: boolean?,
	sinceTs: number?,
}

export type ResolveAssetsRequest = {
	requestId: string,
	path: string?,
	ids: { number }?,
	fix: boolean?,
	checkAll: boolean?,
	maxInstances: number?,
}

export type InstallMeshRequest = {
	requestId: string,
	meshId: string,
	parent: string?,
	name: string?,
	position: { number }?,
	rotation: { number }?,
	size: { number }?,
	scale: number?,
	anchored: boolean?,
	canCollide: boolean?,
	collisionFidelity: string?,
	renderFidelity: string?,
	surfaceAppearanceTemplate: string?,
	pbr: { [string]: any }?,
	placements: { { [string]: any } }?,
	replace: boolean?,
	snapToGround: boolean?,
	embedDepth: number?,
	maxSlopeDeg: number?,
	alignToNormal: boolean?,
	groundPaths: { string }?,
	ignorePaths: { string }?,
	ignoreWater: boolean?,
	respectCanCollide: boolean?,
	rayStartY: number?,
	rayLength: number?,
	yieldEvery: number?,
}

export type RaycastAuditRequest = {
	requestId: string,
	path: string?,
	minX: number?,
	maxX: number?,
	minZ: number?,
	maxZ: number?,
	startY: number?,
	rayLength: number?,
	step: number?,
	maxSamples: number?,
	filterPath: string?,
	ignorePaths: { string }?,
	ignoreWater: boolean?,
}

export type AabbOverlapRequest = {
	requestId: string,
	path: string?,
	mode: string?,
	minOverlap: number?,
	maxPairs: number?,
	ignoreNames: { string }?,
}

export type ApplyLightingRequest = {
	requestId: string,
	preset: string?,
	lighting: { [string]: any }?,
	atmosphere: any?,
	bloom: any?,
	sunRays: any?,
	colorCorrection: any?,
	sky: any?,
	clearExistingEffects: boolean?,
}

export type TerrainSplineRequest = {
	requestId: string,
	kind: string,
	points: { any },
	width: number?,
	depth: number?,
	bankWidth: number?,
	bankMaterial: string?,
	bedMaterial: string?,
	material: string?,
	borderMaterial: string?,
	borderWidth: number?,
	waterSurfaceOffset: number?,
	waterColor: any?,
	waterTransparency: number?,
	waterWaveSize: number?,
	waterWaveSpeed: number?,
	waterReflectance: number?,
	snapToTerrain: boolean?,
	flatten: boolean?,
	clearAbove: number?,
}

return nil
