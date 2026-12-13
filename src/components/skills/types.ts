export type OnboardingVariant = {
  tool: string
  name: string
  path: string
  fingerprint?: string | null
  is_link: boolean
  link_target?: string | null
}

export type OnboardingGroup = {
  name: string
  variants: OnboardingVariant[]
  has_conflict: boolean
}

export type OnboardingPlan = {
  total_tools_scanned: number
  total_skills_found: number
  groups: OnboardingGroup[]
}

export type ToolOption = {
  id: string
  label: string
  supports_project_scope?: boolean
  custom_path?: string
}

export type TagDto = {
  id: number
  name: string
}

export type TagWithCountDto = TagDto & {
  skill_count: number
  updated_at: number
}

export type ManagedSkill = {
  id: string
  name: string
  description?: string | null
  icon_url?: string | null
  icon_emoji?: string | null
  icon_background?: string | null
  source_type: string
  source_ref?: string | null
  source_origin?: 'official' | 'git' | 'package' | 'my_git' | 'third_party_git' | 'local' | string
  origin_kind?: string
  origin_role?: string
  origin_provider?: string | null
  origin_remote_url?: string | null
  origin_owner?: string | null
  origin_repo?: string | null
  update_strategy?: string
  publish_strategy?: string
  origin_manual_override?: boolean
  source_origin_reason?: string | null
  central_path: string
  created_at: number
  updated_at: number
  last_sync_at?: number | null
  status: string
  tags: TagDto[]
  targets: {
    tool: string
    scope: 'global' | 'project' | string
    project_path?: string | null
    mode: string
    status: string
    target_path: string
    synced_at?: number | null
  }[]
}

export type GitSkillCandidate = {
  name: string
  description?: string | null
  subpath: string
}

export type LocalSkillCandidate = {
  name: string
  description?: string | null
  subpath: string
  valid: boolean
  reason?: string | null
}

export type InstallResultDto = {
  skill_id: string
  name: string
  central_path: string
  content_hash?: string | null
}

export type ToolInfoDto = {
  key: string
  label: string
  installed: boolean
  skills_dir: string
  supports_project_scope: boolean
}

export type ToolStatusDto = {
  tools: ToolInfoDto[]
  installed: string[]
  newly_installed: string[]
}

export type UpdateResultDto = {
  changed: boolean
  skill_id: string
  name: string
  content_hash?: string | null
  source_revision?: string | null
  updated_targets: string[]
}

export type UpdateCheckResultDto = {
  skill_id: string
  name: string
  checkable: boolean
  has_update: boolean
  has_local_changes: boolean
  current_revision?: string | null
  latest_revision?: string | null
  current_hash?: string | null
  latest_hash?: string | null
  message?: string | null
}

export type PublishResultDto = {
  skill_id: string
  name: string
  commit?: string | null
  pushed: boolean
}

export type FeaturedSkillDto = {
  slug: string
  name: string
  summary: string
  downloads: number
  stars: number
  source_url: string
}

export type OnlineSkillDto = {
  name: string
  installs: number
  source: string
  source_url: string
}

export type ExploreSourceConfigDto = {
  id: string
  name: string
  kind: string
  endpoint: string
  enabled: boolean
  builtin: boolean
}

export type ExploreSkillDto = {
  id: string
  name: string
  summary: string
  sourceUrl: string
  sourceName: string
  sourceKind: string
  downloads: number
  stars: number
}

export type ExploreFetchResultDto = {
  skills: ExploreSkillDto[]
  errors: string[]
}

export type SkillFileEntry = {
  path: string
  size: number
}

export type ToolDirOverride = {
  tool_key: string
  label: string
  default_dir: string
  current_dir: string
  has_override: boolean
}

export type CustomScanDirEntry = {
  name: string
  path: string
}

export type OriginRules = {
  myGitOwners: string[]
  myGitRepos: string[]
  officialGitRepos: string[]
}

export type GithubOwnerEntry = {
  login: string
  repoCount: number
  avatarUrl?: string | null
}

/// WebDAV connection profile used for remote backup / restore.
export type WebDavConfigDto = {
  url: string
  user: string
  password: string
  remoteDir: string
}

/// Aggregated, serializable application configuration (backup / restore unit).
export type AppConfigDto = {
  configVersion: number
  language?: string | null
  storagePath?: string | null
  gitCacheCleanupDays: number
  gitCacheTtlSecs: number
  githubToken: string
  originRules: OriginRules
  currentAuthor: {
    name: string
    email: string
    githubLogin: string
    githubUrl: string
    source: string
  }
  toolDirOverrides: ToolDirOverride[]
  customScanDirs: CustomScanDirEntry[]
  exploreSources: ExploreSourceConfigDto[]
  webdav?: WebDavConfigDto | null
  exportedAt?: string | null
}

/// Result of validating a GitHub personal access token.
export type GithubTokenStatusDto = {
  valid: boolean
  login?: string | null
  scopes: string[]
  error?: string | null
}

export type ProfileConflictDto = {
  path: string
  reason: string
}

export type ProfileSyncOptionsDto = {
  strategy: 'abort' | 'local' | 'remote'
  applyDeletions: boolean
}

export type ProfilePreviewDto = ProfileSyncOptionsDto & {
  token: string
  installs: string[]
  targetAdds: string[]
  targetRemovals: string[]
  targetRefreshes: string[]
  deletions: string[]
  pendingDeletions: string[]
  configChanges: string[]
  metadataChanges: string[]
  blockers: string[]
  willUpload: boolean
}

export type ProfileStepDto = {
  kind: 'verify' | 'config' | 'install' | 'tags' | 'origin' | 'target' | 'remove' | 'delete' | 'upload' | 'baseline'
  name: string
  tool: string
  status: 'pending' | 'unknown' | 'completed' | 'failed'
}

export type ProfileReceiptDto = ProfileSyncOptionsDto & {
  runId: string
  attempt: number
  steps: ProfileStepDto[]
}

export type ProfileReceiptState = ProfileReceiptDto | null | 'loading' | 'unreadable'

export type ProfileResumePlanDto = ProfileSyncOptionsDto & {
  runId: string
  reconciledUpload: boolean
  steps: ProfileStepDto[]
  blockers: string[]
  token: string | null
}

export type ProfileSyncReportDto = {
  profileId: string
  deviceId: string
  remoteFound: boolean
  uploaded: boolean
  changed: boolean
  conflicts: ProfileConflictDto[]
  conflictStrategy: 'abort' | 'local' | 'remote' | string
  conflictsResolved: boolean
  installed: string[]
  updated: string[]
  deleted: string[]
  pendingDeletions: string[]
  syncedTargets: string[]
  removedTargets: string[]
  skippedLocal: string[]
  projectRepositories: string[]
  missingProjects: string[]
  failures: [string, string][]
}

export type DevicePipelineReportDto = {
  mode: 'status' | 'pull' | 'publish' | string
  state: 'ready' | 'running' | 'completed' | 'partial' | 'conflict' | string
  stages: { id: string; status: string; message: string }[]
  profile: ProfileSyncReportDto | null
  diagnostics?: {
    webdav: 'not_configured' | 'unavailable' | 'checked'
    remoteVersionsUnverified: number
    issues: {
      code: 'source_missing' | 'source_unknown' | 'central_missing' | 'agent_link_broken' | 'agent_copy_missing' | 'path_unreadable'
      skillId: string
      skillName: string
      targetId?: string
      tool?: string
    }[]
  }
  localAhead: number
  remoteAhead: number
  dirtyRepositories: number
  pushableRepositories: number
  pullableSkills: number
  localOnlySkills: string[]
  pushed: string[]
  noChanges: string[]
  backupRemotePath: string | null
  failures: [string, string][]
}

export type RegistryTargetDto = {
  tool: string
  scope: string
  path: string
  mode: string
  actualMode: string | null
  state: string
}

export type RegistryInstanceDto = {
  name: string
  path: string
  state: string
  registered: boolean
  managedId: string | null
  centralPath: string | null
  sourcePath: string | null
  sourceState: string | null
  sourceType: 'local' | 'git' | 'package' | 'unknown'
  evidence: string
  repository: string | null
  subpath: string | null
  revision: string | null
  dirty: boolean | null
  package: string | null
  groupKey: string | null
  ownership: string
  visibility: string
  publishPermission: string
  targets: RegistryTargetDto[]
}

export type RegistryListDto = {
  instances: RegistryInstanceDto[]
  truncated: boolean
  skipped: number
}

export type RegistryRegistrationDto = {
  added: boolean
  instance: RegistryInstanceDto
}

export type DesktopCliStatusDto =
  | { state: 'checking' | 'disabled' | 'notInstalled' | 'invalidBundle' | 'unverified' | 'blocked' }
  | { state: 'installed' | 'current' | 'needsUpdate' | 'newer'; command: string; onPath: boolean }
