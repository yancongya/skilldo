import { memo } from 'react'
import { ArrowLeft } from 'lucide-react'
import type { TFunction } from 'i18next'
import type {
  CustomScanDirEntry,
  ExploreSourceConfigDto,
  GithubOwnerEntry,
  GithubTokenStatusDto,
  OriginRules,
  DevicePipelineReportDto,
  ProfilePreviewDto,
  ProfileReceiptState,
  ProfileResumePlanDto,
  ProfileSyncOptionsDto,
  ProfileSyncReportDto,
  ToolDirOverride,
  ToolStatusDto,
  WebDavConfigDto,
} from './types'
import {
  LanguageSection,
  StorageSection,
  GitCacheSection,
  GithubTokenSection,
  OriginRulesSection,
  ExploreSourcesSection,
  ToolDirSection,
  ScanDirsSection,
  UpdateSection,
  StatusOverviewSection,
  BackupSyncSection,
} from './settings'

type SettingsPageProps = {
  isTauri: boolean
  language: string
  storagePath: string
  gitCacheCleanupDays: number
  gitCacheTtlSecs: number
  githubToken: string
  githubTokenConfigured: boolean
  originRules: OriginRules
  toolDirOverrides: ToolDirOverride[]
  onPickStoragePath: () => void
  onToggleLanguage: () => void
  onGitCacheCleanupDaysChange: (nextDays: number) => void
  onGitCacheTtlSecsChange: (nextSecs: number) => void
  onClearGitCacheNow: () => void
  onGithubTokenChange: (token: string) => void
  onOriginRulesChange: (rules: OriginRules) => void
  onSetToolDirOverride: (toolKey: string, path: string) => void
  onResetToolDirOverride: (toolKey: string) => void
  customScanDirs: CustomScanDirEntry[]
  onAddCustomScanDir: (path?: string) => void
  onRemoveCustomScanDir: (path: string) => void
  onBack: () => void
  t: TFunction
  exploreSources: ExploreSourceConfigDto[]
  onSaveExploreSources: (sources: ExploreSourceConfigDto[]) => void
  onValidateGithubToken: (token: string) => Promise<GithubTokenStatusDto>
  toolStatus: ToolStatusDto | null
  webdav: WebDavConfigDto | null
  webdavPasswordConfigured: boolean
  onSaveWebdav: (webdav: WebDavConfigDto) => Promise<void>
  onBackupWebdav: () => Promise<void>
  onListGithubOwners: () => Promise<GithubOwnerEntry[]>
  onPreviewProfile: (options: ProfileSyncOptionsDto) => Promise<ProfilePreviewDto>
  profileReceipt: ProfileReceiptState
  onReadProfileReceipt: () => Promise<void>
  onPreviewProfileResume: () => Promise<ProfileResumePlanDto>
  onApplyProfile: (plan: ProfilePreviewDto | ProfileResumePlanDto) => Promise<ProfileSyncReportDto>
  onDeviceStatus: () => Promise<DevicePipelineReportDto>
}

const SettingsPage = ({
  isTauri,
  language,
  storagePath,
  gitCacheCleanupDays,
  gitCacheTtlSecs,
  githubToken,
  githubTokenConfigured,
  originRules,
  toolDirOverrides,
  onPickStoragePath,
  onToggleLanguage,
  onGitCacheCleanupDaysChange,
  onGitCacheTtlSecsChange,
  onClearGitCacheNow,
  onGithubTokenChange,
  onOriginRulesChange,
  onSetToolDirOverride,
  onResetToolDirOverride,
  customScanDirs,
  onAddCustomScanDir,
  onRemoveCustomScanDir,
  onBack,
  t,
  exploreSources,
  onSaveExploreSources,
  onValidateGithubToken,
  toolStatus,
  webdav,
  webdavPasswordConfigured,
  onSaveWebdav,
  onBackupWebdav,
  onListGithubOwners,
  onPreviewProfile,
  profileReceipt,
  onReadProfileReceipt,
  onPreviewProfileResume,
  onApplyProfile,
  onDeviceStatus,
}: SettingsPageProps) => {
  return (
    <div className="settings-page">
      <div className="detail-header">
        <button className="detail-back-btn" type="button" onClick={onBack}>
          <ArrowLeft size={16} />
          {t('detail.back')}
        </button>
        <div className="detail-skill-name">{t('settings')}</div>
      </div>
      <div className="settings-page-body">
        <LanguageSection
          language={language}
          onToggleLanguage={onToggleLanguage}
          t={t}
        />

        <StorageSection
          storagePath={storagePath}
          onPickStoragePath={onPickStoragePath}
          t={t}
        />

        <GitCacheSection
          gitCacheCleanupDays={gitCacheCleanupDays}
          gitCacheTtlSecs={gitCacheTtlSecs}
          onGitCacheCleanupDaysChange={onGitCacheCleanupDaysChange}
          onGitCacheTtlSecsChange={onGitCacheTtlSecsChange}
          onClearGitCacheNow={onClearGitCacheNow}
          t={t}
        />

        <GithubTokenSection
          isTauri={isTauri}
          githubToken={githubToken}
          githubTokenConfigured={githubTokenConfigured}
          onGithubTokenChange={onGithubTokenChange}
          onValidateGithubToken={onValidateGithubToken}
          t={t}
        />

        <OriginRulesSection
          isTauri={isTauri}
          originRules={originRules}
          onOriginRulesChange={onOriginRulesChange}
          onListGithubOwners={onListGithubOwners}
          t={t}
        />

        <ExploreSourcesSection
          exploreSources={exploreSources}
          onSaveExploreSources={onSaveExploreSources}
          t={t}
        />

        <ToolDirSection
          isTauri={isTauri}
          toolDirOverrides={toolDirOverrides}
          toolStatus={toolStatus}
          onSetToolDirOverride={onSetToolDirOverride}
          onResetToolDirOverride={onResetToolDirOverride}
          t={t}
        />

        <ScanDirsSection
          customScanDirs={customScanDirs}
          onAddCustomScanDir={onAddCustomScanDir}
          onRemoveCustomScanDir={onRemoveCustomScanDir}
          t={t}
        />

        <UpdateSection isTauri={isTauri} t={t} />

        <StatusOverviewSection
          t={t}
        />

        <BackupSyncSection
          isTauri={isTauri}
          webdav={webdav}
          webdavPasswordConfigured={webdavPasswordConfigured}
          onSaveWebdav={onSaveWebdav}
          onBackupWebdav={onBackupWebdav}
          onPreviewProfile={onPreviewProfile}
          profileReceipt={profileReceipt}
          onReadProfileReceipt={onReadProfileReceipt}
          onPreviewProfileResume={onPreviewProfileResume}
          onApplyProfile={onApplyProfile}
          onDeviceStatus={onDeviceStatus}
          t={t}
        />

      </div>
    </div>
  )
}

export default memo(SettingsPage)
