import { memo, useCallback, useEffect, useRef, useState } from 'react'
import { ChevronDown, RefreshCw } from 'lucide-react'
import { toast } from 'sonner'
import type { TFunction } from 'i18next'
import type {
  DevicePipelineReportDto,
  ProfilePreviewDto,
  ProfileReceiptState,
  ProfileResumePlanDto,
  ProfileStepDto,
  ProfileSyncOptionsDto,
  ProfileSyncReportDto,
  WebDavConfigDto,
} from '../types'

type SyncAction = 'save' | 'preview' | 'apply' | 'backup' | 'read' | 'resumePreview' | 'resume'

const safeScope: ProfileSyncOptionsDto = { strategy: 'abort', applyDeletions: false }
const configLabels: Record<string, string> = {
  language: 'interfaceLanguage',
  gitCacheCleanupDays: 'gitCacheCleanupDays',
  gitCacheTtlSecs: 'gitCacheTtlSecs',
  originRules: 'originRulesTitle',
  exploreSources: 'exploreSourcesTitle',
}

// Error chains may contain private URLs or credentials. Only show known categories.
function failureKey(reason: string) {
  if (reason.startsWith('Git Profile lock not restored')) return 'git'
  if (reason.startsWith('Duplicate Profile Skill destination')) return 'duplicate'
  if (reason.startsWith('删除失败')) return 'deletion'
  if (reason.startsWith('移除目标') || reason.startsWith('同步目标')) return 'target'
  if (reason.startsWith('恢复标签') || reason.startsWith('恢复来源覆盖')) return 'metadata'
  return 'other'
}

function resumeBlockerKey(message: string) {
  if (message.startsWith('WebDAV write outcome')) return 'uncertain'
  if (message.startsWith('WebDAV conflict')) return 'remoteChanged'
  if (message.startsWith('Local state changed')) return 'localChanged'
  if (message.startsWith('This Profile execution already completed')) return 'alreadyDone'
  if (message.includes('target path') || message.includes('target already exists')) return 'occupied'
  if (message.includes('Git lock')) return 'lock'
  return 'unverified'
}

type BackupSyncSectionProps = {
  isTauri: boolean
  webdav: WebDavConfigDto | null
  webdavPasswordConfigured: boolean
  onSaveWebdav: (webdav: WebDavConfigDto) => Promise<void>
  onBackupWebdav: () => Promise<void>
  onPreviewProfile: (options: ProfileSyncOptionsDto) => Promise<ProfilePreviewDto>
  profileReceipt: ProfileReceiptState
  onReadProfileReceipt: () => Promise<void>
  onPreviewProfileResume: () => Promise<ProfileResumePlanDto>
  onApplyProfile: (plan: ProfilePreviewDto | ProfileResumePlanDto) => Promise<ProfileSyncReportDto>
  onDeviceStatus: () => Promise<DevicePipelineReportDto>
  t: TFunction
}

const BackupSyncSection = memo(function BackupSyncSection({
  isTauri,
  webdav,
  webdavPasswordConfigured,
  onSaveWebdav,
  onBackupWebdav,
  onPreviewProfile,
  profileReceipt,
  onReadProfileReceipt,
  onPreviewProfileResume,
  onApplyProfile,
  onDeviceStatus,
  t,
}: BackupSyncSectionProps) {
  const [draft, setDraft] = useState<WebDavConfigDto | null>(null)
  const connection = draft ?? webdav ?? { url: '', user: '', password: '', remoteDir: '' }
  const configured = Boolean(webdav?.url.trim())
  const dirty = Boolean(draft && (draft.password || draft.url !== (webdav?.url ?? '') ||
    draft.user !== (webdav?.user ?? '') || draft.remoteDir !== (webdav?.remoteDir ?? '')))
  const [scope, setScope] = useState<ProfileSyncOptionsDto>(safeScope)
  const [preview, setPreview] = useState<{
    plan: ProfilePreviewDto | ProfileResumePlanDto
    endpoint: WebDavConfigDto | null
    source?: ProfileReceiptState
  } | null>(null)
  const current = preview?.endpoint === webdav && !dirty ? preview.plan : null
  const plan = current && 'willUpload' in current ? current : null
  const latest = typeof profileReceipt === 'object' ? profileReceipt : null
  const remaining = latest?.steps.filter(step => step.status !== 'completed') ?? []
  const completed = latest?.steps.filter(step => step.status === 'completed') ?? []
  const resume = current && 'reconciledUpload' in current && preview?.source === latest ? current : null
  const [receipt, setReceipt] = useState<ProfileSyncReportDto | null>(null)
  const [errorKey, setErrorKey] = useState<string | null>(null)
  const [pending, setPending] = useState<SyncAction | null>(null)
  const inFlight = useRef(false)
  const [deviceReport, setDeviceReport] = useState<DevicePipelineReportDto | null>(null)
  const [statusBusy, setStatusBusy] = useState(false)
  const [statusError, setStatusError] = useState(false)
  const diagnostics = deviceReport?.diagnostics
  const [webdavConfigOpen, setWebdavConfigOpen] = useState(false)
  const [lastBackupStatus, setLastBackupStatus] = useState<'pending' | 'success' | 'failed'>('pending')
  const busy = pending !== null || statusBusy || profileReceipt === 'loading'
  const ready = isTauri && configured && !busy && !dirty
  const canApply = ready && plan && plan.token && !plan.blockers.length &&
    plan.strategy === scope.strategy && plan.applyDeletions === scope.applyDeletions
  const canResume = ready && resume && resume.token && !resume.blockers.length && resume.steps.length > 0

  const checkDeviceStatus = useCallback(async () => {
    if (!isTauri || inFlight.current) return
    inFlight.current = true
    setStatusBusy(true)
    setStatusError(false)
    setPreview(null)
    try {
      setDeviceReport(await onDeviceStatus())
    } catch {
      setDeviceReport(null)
      setStatusError(true)
    } finally {
      inFlight.current = false
      setStatusBusy(false)
    }
  }, [isTauri, onDeviceStatus])

  useEffect(() => {
    void checkDeviceStatus()
  }, [checkDeviceStatus])

  function resetPlan(next: ProfileSyncOptionsDto = safeScope) {
    setScope(next)
    setPreview(null)
    setReceipt(null)
    setErrorKey(null)
  }

  function editConnection(patch: Partial<WebDavConfigDto>) {
    resetPlan()
    setDraft({ ...connection, ...patch })
  }

  async function run(action: SyncAction) {
    if (inFlight.current || busy || !isTauri || (action !== 'save' && action !== 'read' && !ready)) return
    if (action === 'apply' && !canApply) return
    if (action === 'resumePreview' && !remaining.length) return
    if (action === 'resume' && !canResume) return
    inFlight.current = true
    setPending(action)
    resetPlan(action === 'preview' ? scope : safeScope)
    try {
      if (action === 'save') {
        await onSaveWebdav(connection)
        setDraft(null)
        setLastBackupStatus('pending')
        setDeviceReport(null)
        toast.success(t('saveWebdav'))
      } else if (action === 'backup') {
        await onBackupWebdav()
        setLastBackupStatus('success')
        toast.success(t('backupDone'))
      } else if (action === 'preview') {
        const result = await onPreviewProfile(scope)
        if (!result.token || result.strategy !== scope.strategy || result.applyDeletions !== scope.applyDeletions) {
          setErrorKey('previewFailed')
          return
        }
        setPreview({ plan: result, endpoint: webdav })
      } else if (action === 'read') {
        await onReadProfileReceipt()
      } else if (action === 'resumePreview') {
        const result = await onPreviewProfileResume()
        if (!latest || result.runId !== latest.runId || result.strategy !== latest.strategy ||
          result.applyDeletions !== latest.applyDeletions) {
          setErrorKey('resumeStale')
          await onReadProfileReceipt()
          return
        }
        setPreview({ plan: result, endpoint: webdav, source: latest })
      } else {
        const approved = action === 'resume' ? resume : plan
        if (!approved) return
        setDeviceReport(null)
        setReceipt(await onApplyProfile(approved))
      }
    } catch (error) {
      if (action === 'backup') setLastBackupStatus('failed')
      const reason = String(error)
      if (action === 'apply' && reason.includes('Profile preview is stale')) setErrorKey('stale')
      else if (reason.includes('PROFILE_RESUME_STALE')) setErrorKey('resumeStale')
      else if (reason.includes('PROFILE_RESUME_BINDING')) setErrorKey('resumeBinding')
      else if (reason.includes('PROFILE_REMOTE_CONFLICT')) setErrorKey('remoteConflict')
      else setErrorKey(`${action}Failed`)
    } finally {
      inFlight.current = false
      setPending(null)
    }
  }

  function renderStep(step: ProfileStepDto, index: number, planned = false) {
    const indicator = step.status === 'failed' ? 'error' : step.status === 'completed' ? '' : 'pending'
    return (
      <div key={index} className="settings-sync-stage"
        data-testid={planned ? 'profile-resume-step' : 'profile-receipt-step'}
        data-kind={step.kind} data-status={step.status}>
        {!planned && <>
          <span className={`settings-sync-stage-dot ${indicator}`} aria-hidden="true" />
          <strong>{t(`profileReceipt.status.${step.status}`)}</strong>
        </>}
        <span>{t(`profileReceipt.kind.${step.kind}`)}{step.name && ` · ${step.name}`}{step.tool && ` → ${step.tool}`}</span>
      </div>
    )
  }

  const failed = receipt && (receipt.failures.length > 0 || (receipt.conflicts.length > 0 && !receipt.conflictsResolved))
  const rows = plan ? [
    ['installs', plan.installs],
    ['targetAdds', plan.targetAdds],
    ['targetRefreshes', plan.targetRefreshes],
    ['targetRemovals', plan.targetRemovals],
    ['configChanges', plan.configChanges.map(key => t(configLabels[key] ?? key))],
    ['metadataChanges', plan.metadataChanges],
    ['pendingDeletions', plan.pendingDeletions],
    ['deletions', plan.deletions],
  ] as const : []

  return (
    <>
      <div className="settings-section-divider" />
      <div className="settings-section-title">{t('backupRestoreTitle')}</div>

      {/* WebDAV 连接（折叠） */}
      <button
        type="button"
        className="settings-section-subtitle settings-collapsible-header"
        onClick={() => setWebdavConfigOpen((v) => !v)}
        aria-expanded={webdavConfigOpen}
      >
        <span className="settings-collapsible-arrow">{webdavConfigOpen ? '▾' : '▸'}</span>
        {t('webdavConfig')}
        <span className={`settings-webdav-connected ${configured ? '' : 'muted'}`}>
          {configured ? t('webdavConnected') : t('webdavNotConfigured')}
        </span>
      </button>
      {dirty && <p role="status" className="settings-helper">{t('profilePlan.unsaved')}</p>}
      {webdavConfigOpen ? (
        <fieldset className="settings-webdav-config" disabled={busy || !isTauri}>
          <div className="settings-webdav-grid">
            <label className="settings-field">
              <span>{t('webdavUrl')}</span>
              <input
                type="text"
                value={connection.url}
                placeholder="https://dav.example.com/remote.php/dav/files/me"
                onChange={(e) => editConnection({ url: e.target.value })}
              />
            </label>
            <label className="settings-field">
              <span>{t('webdavUser')}</span>
              <input type="text" value={connection.user} onChange={(e) => editConnection({ user: e.target.value })} />
            </label>
            <label className="settings-field">
              <span>{t('webdavPassword')}</span>
              <input
                type="password"
                value={connection.password}
                placeholder={webdavPasswordConfigured ? t('webdavPasswordPlaceholder') : ''}
                onChange={(e) => editConnection({ password: e.target.value })}
              />
            </label>
            <label className="settings-field">
              <span>{t('webdavRemoteDir')}</span>
              <input
                type="text"
                value={connection.remoteDir}
                placeholder="skilldo"
                onChange={(e) => editConnection({ remoteDir: e.target.value })}
              />
            </label>
          </div>
          <div className="settings-tool-dir-actions" style={{ marginTop: 12 }}>
            <button className="btn btn-secondary btn-sm" type="button" onClick={() => void run('save')}>
              {t(pending === 'save' ? 'deviceWorking' : 'saveWebdav')}
            </button>
            {dirty && (
              <button className="btn btn-secondary btn-sm" type="button" onClick={() => setDraft(null)}>
                {t('cancel')}
              </button>
            )}
          </div>
        </fieldset>
      ) : null}

      <div className="settings-field">
        <strong className="settings-label">{t('profileSync')}</strong>
        <p className="settings-helper">{t('profileSyncHint')}</p>
        <label className="settings-label" htmlFor="profile-strategy">{t('profilePlan.strategy')}</label>
        <div className="settings-select-wrap">
          <select
            className="settings-select"
            id="profile-strategy"
            data-testid="profile-strategy"
            value={scope.strategy}
            disabled={!ready}
            onChange={event => resetPlan({ ...scope, strategy: event.target.value as ProfileSyncOptionsDto['strategy'] })}
          >
            <option value="abort">{t('profilePlan.abort')}</option>
            <option value="local">{t('profileUseLocal')}</option>
            <option value="remote">{t('profileUseRemote')}</option>
          </select>
          <ChevronDown className="settings-select-caret" aria-hidden="true" />
        </div>
        <label className="settings-input-row settings-label">
          <input
            type="checkbox"
            data-testid="profile-deletions"
            checked={scope.applyDeletions}
            disabled={!ready}
            onChange={event => resetPlan({ ...scope, applyDeletions: event.target.checked })}
          />
          {t('profilePlan.includeDeletions')}
        </label>
        <div className="settings-sync-buttons">
          <button
            className="btn btn-primary btn-sm"
            data-testid="profile-preview"
            type="button"
            disabled={!ready}
            onClick={() => void run('preview')}
          >
            <RefreshCw size={14} aria-hidden="true" />
            {t(pending === 'preview' ? 'deviceWorking' : 'profilePlan.preview')}
          </button>
          <button
            className="btn btn-secondary btn-sm"
            type="button"
            disabled={!isTauri || dirty || busy}
            onClick={() => void checkDeviceStatus()}
          >
            {t('deviceStatus')}
          </button>
        </div>
        {plan && (
          <div className="settings-sync-dashboard" data-testid="profile-plan" style={{ overflowWrap: 'anywhere' }}>
            <strong className="settings-label">{t('profilePlan.title')}</strong>
            <p className="settings-helper">{t(plan.willUpload ? 'profilePlan.upload' : 'profilePlan.noUpload')}</p>
            {plan.blockers.length > 0 && (
              <div role="alert">
                <strong className="settings-update-error">{t('profilePlan.blockers')}</strong>
                {plan.blockers.map((message, i) => <p className="text-sm" key={i}>{message}</p>)}
              </div>
            )}
            <dl className="settings-sync-stages">
              {rows.map(([key, items]) => items.length > 0 && (
                <div key={key} className="mt-2">
                  <dt className="settings-label">{t(`profilePlan.${key}`)} ({items.length})</dt>
                  {items.map((item, i) => <dd className="text-sm" key={i}>{item}</dd>)}
                </div>
              ))}
            </dl>
            {!rows.some(([, items]) => items.length) && !plan.blockers.length &&
              <p className="settings-helper">{t('profilePlan.noLocalChanges')}</p>}
            {plan.deletions.length > 0 && <p className="settings-update-error">{t('profileApplyDeletionsConfirm')}</p>}
            <div className="settings-sync-buttons">
              <button
                className="btn btn-primary btn-sm"
                type="button"
                data-testid="profile-apply"
                disabled={!canApply}
                onClick={() => void run('apply')}
              >
                {t('profilePlan.apply')}
              </button>
              <button
                className="btn btn-secondary btn-sm"
                type="button"
                data-testid="profile-cancel"
                disabled={busy}
                onClick={() => resetPlan()}
              >
                {t('cancel')}
              </button>
            </div>
          </div>
        )}
        {(pending === 'apply' || pending === 'resume') && <p role="status">{t('profileSyncing')}</p>}
        {receipt && (
          <div data-testid="profile-result" role={failed ? 'alert' : 'status'} style={{ overflowWrap: 'anywhere' }}>
            <strong className={failed ? 'settings-update-error' : 'settings-label'}>
              {t(failed ? 'profilePlan.incomplete' : 'profileSyncDone')}
            </strong>
            <p className="settings-helper">
              {t('profilePlan.summary', {
                installed: receipt.installed.length, synced: receipt.syncedTargets.length,
                removed: receipt.removedTargets.length, deleted: receipt.deleted.length,
                pending: receipt.pendingDeletions.length, failures: receipt.failures.length,
              })}
            </p>
            <p className="settings-helper">{t(receipt.uploaded ? 'profilePlan.uploaded' : 'profilePlan.notUploaded')}</p>
            {receipt.conflicts.length > 0 && !receipt.conflictsResolved &&
              <p>{t('profileConflictsFound', { count: receipt.conflicts.length })}</p>}
            {receipt.failures.map(([name, reason], i) => (
              <p key={i} className="settings-update-error">
                <span>{name}</span>
                <span>{t(`profilePlan.failure.${failureKey(reason)}`)}</span>
              </p>
            ))}
          </div>
        )}
      </div>
      {errorKey && <p role="alert" data-testid="profile-result" className="settings-update-error">{t(`profilePlan.${errorKey}`)}</p>}
      {isTauri && (
        <div className="settings-sync-dashboard" data-testid="profile-receipt" style={{ overflowWrap: 'anywhere' }}>
          <strong className="settings-label">{t('profileReceipt.title')}</strong>
          {profileReceipt === null && <p className="settings-helper">{t('profileReceipt.empty')}</p>}
          {profileReceipt === 'loading' && <p role="status">{t('deviceWorking')}</p>}
          {profileReceipt === 'unreadable' && <p role="alert">{t('profileReceipt.unreadable')}</p>}
          {latest && (
            <>
              <p className="settings-helper">{t('profileReceipt.scope', {
                attempt: latest.attempt,
                strategy: t(latest.strategy === 'abort' ? 'profilePlan.abort' :
                  latest.strategy === 'remote' ? 'profileUseRemote' : 'profileUseLocal'),
                deletion: t(latest.applyDeletions ? 'profileReceipt.included' : 'profileReceipt.excluded'),
              })}</p>
              <div className="settings-sync-stages">
                {remaining.map((step, i) => renderStep(step, i))}
                {completed.length > 0 && (
                  <details>
                    <summary className="settings-helper">{t('profileReceipt.completed', { total: completed.length })}</summary>
                    {completed.map((step, i) => renderStep(step, i))}
                  </details>
                )}
              </div>
              {remaining.length > 0 && <p className="settings-helper">{t('profileReceipt.hint')}</p>}
            </>
          )}
          <div className="settings-sync-buttons">
            <button className="btn btn-secondary btn-sm" type="button" data-testid="profile-receipt-refresh"
              disabled={busy} onClick={() => void run('read')}>
              {t('profileReceipt.refresh')}
            </button>
            {remaining.length > 0 && (
              <button className="btn btn-secondary btn-sm" type="button" data-testid="profile-resume-preview"
                disabled={!ready} onClick={() => void run('resumePreview')}>
                {t(pending === 'resumePreview' ? 'deviceWorking' : 'profileReceipt.preview')}
              </button>
            )}
          </div>
          {resume && (
            <div className="mt-2" data-testid="profile-resume-plan">
              <strong className="settings-label">{t('profileReceipt.plan')}</strong>
              {resume.blockers.length > 0 ? (
                <div role="alert">
                  {[...new Set(resume.blockers.map(resumeBlockerKey))].map(key => (
                    <p className="settings-update-error" key={key}>{t(`profileReceipt.blocker.${key}`)}</p>
                  ))}
                </div>
              ) : (
                <>
                  <p className="settings-helper">
                    {t(resume.reconciledUpload ? 'profileReceipt.reconciled' :
                      resume.steps.some(step => step.kind === 'upload') ? 'profilePlan.upload' : 'profilePlan.noUpload')}
                  </p>
                  {resume.steps.map((step, i) => renderStep(step, i, true))}
                </>
              )}
              <div className="settings-sync-buttons">
                <button className="btn btn-primary btn-sm" type="button" data-testid="profile-resume-apply"
                  disabled={!canResume} onClick={() => void run('resume')}>
                  {t('profileReceipt.apply')}
                </button>
                <button className="btn btn-secondary btn-sm" type="button" data-testid="profile-resume-cancel"
                  disabled={busy} onClick={() => resetPlan()}>
                  {t('cancel')}
                </button>
              </div>
            </div>
          )}
        </div>
      )}
      <div className="settings-field">
        <strong className="settings-label">{t('webdav')}</strong>
        <p className="settings-helper">{t('webdavHint')}</p>
        <div className="settings-input-row">
          <button
            className="btn btn-secondary btn-sm"
            data-testid="webdav-backup"
            type="button"
            disabled={!ready || Boolean(current)}
            onClick={() => void run('backup')}
          >
            {t(pending === 'backup' ? 'deviceWorking' : 'backupToWebdav')}
          </button>
          {configured && <span className="settings-helper">{t(`webdavBackupStatus.${lastBackupStatus}`)}</span>}
        </div>
      </div>
      {statusBusy && <p role="status">{t('deviceDiagnostics.checking')}</p>}
      {statusError && <p role="alert">{t('deviceDiagnostics.failed')}</p>}

      {/* 同步状态仪表板 */}
      {deviceReport && !statusBusy ? (
        <div className="settings-sync-dashboard">
          <div className="settings-sync-stats">
            <div className="settings-sync-stat">
              <span className="settings-sync-stat-value">{diagnostics ? t(`deviceDiagnostics.states.${deviceReport.state}`) : deviceReport.state}</span>
              <span className="settings-sync-stat-label">{t('syncState')}</span>
            </div>
            <div className="settings-sync-stat">
              <span className="settings-sync-stat-value">{deviceReport.pushableRepositories}</span>
              <span className="settings-sync-stat-label">{t('syncPushable')}</span>
            </div>
            <div className="settings-sync-stat">
              <span className="settings-sync-stat-value">{deviceReport.dirtyRepositories}</span>
              <span className="settings-sync-stat-label">{t('syncDirty')}</span>
            </div>
            <div className="settings-sync-stat">
              <span className="settings-sync-stat-value">{deviceReport.pullableSkills}</span>
              <span className="settings-sync-stat-label">{t(diagnostics ? 'deviceDiagnostics.nonLocal' : 'syncPullable')}</span>
            </div>
            {deviceReport.failures.length > 0 && (
              <div className="settings-sync-stat settings-sync-stat-err">
                <span className="settings-sync-stat-value">{deviceReport.failures.length}</span>
                <span className="settings-sync-stat-label">{t('syncFailures')}</span>
              </div>
            )}
          </div>
          {deviceReport.stages.length > 0 && (
            <div className="settings-sync-stages">
              {deviceReport.stages.map((item) => (
                <div className="settings-sync-stage" key={item.id}>
                  <span className={`settings-sync-stage-dot ${item.status}`} />
                  <span>{diagnostics && item.id === 'inspect' ? t('deviceDiagnostics.inspected') : item.message}</span>
                </div>
              ))}
            </div>
          )}
          {diagnostics && (
            <div className="settings-sync-stages">
              <div className="settings-sync-stage">
                <span className={`settings-sync-stage-dot ${diagnostics.webdav === 'checked' ? '' : 'pending'}`} />
                <span>{t(`deviceDiagnostics.webdav.${diagnostics.webdav}`)}</span>
              </div>
              {diagnostics.remoteVersionsUnverified > 0 && (
                <div className="settings-sync-stage">
                  <span className="settings-sync-stage-dot pending" />
                  <span>{t('deviceDiagnostics.remoteUnchecked', { count: diagnostics.remoteVersionsUnverified })}</span>
                </div>
              )}
              {diagnostics.issues.map((issue, index) => (
                <div className="settings-update-error" key={`${issue.skillId}-${issue.targetId ?? ''}-${issue.code}-${index}`}>
                  <span>{issue.skillName}{issue.tool ? ` (${issue.tool})` : ''}</span>
                  <span>{t(`deviceDiagnostics.issues.${issue.code}`)}</span>
                </div>
              ))}
            </div>
          )}
          {deviceReport.failures.map(([name, error]) => (
            <div className="settings-update-error" key={`${name}-${error}`}>
              <span>{name}</span><span>{error}</span>
            </div>
          ))}
        </div>
      ) : null}

    </>
  )
})

export default BackupSyncSection
