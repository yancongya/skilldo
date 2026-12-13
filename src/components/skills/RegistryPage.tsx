import { memo, useEffect, useMemo, useRef, useState } from 'react'
import { ChevronRight, FolderOpen, GitBranch, Search } from 'lucide-react'
import type { TFunction } from 'i18next'
import type { RegistryInstanceDto, RegistryListDto, RegistryRegistrationDto } from './types'

type RegistryPageProps = {
  inventory: RegistryListDto | null
  loading: boolean
  onRegister: (path: string) => Promise<RegistryRegistrationDto | undefined>
  invokeTauri: <T>(command: string, args?: Record<string, unknown>) => Promise<T>
  t: TFunction
}

const needsAttention = (item: RegistryInstanceDto) =>
  item.state !== 'ready' ||
  (item.sourceState !== null && item.sourceState !== 'ready') ||
  item.targets.some((target) => target.state !== 'ready')

function groupInstances(instances: RegistryInstanceDto[], query: string, issuesOnly: boolean) {
  const groups = new Map<string, RegistryInstanceDto[]>()
  const needle = query.trim().toLowerCase()
  for (const item of instances) {
    if (issuesOnly && !needsAttention(item)) continue
    if (needle && ![
      item.name, item.path, item.centralPath, item.sourcePath, item.repository,
      item.subpath, item.package, item.revision, ...item.targets.map((target) => target.tool),
    ].some((value) => value?.toLowerCase().includes(needle))) continue

    const key = item.groupKey ?? (item.managedId ? 'managed:' + item.managedId : 'path:' + item.path)
    const group = groups.get(key)
    if (group) group.push(item)
    else groups.set(key, [item])
  }
  return Array.from(groups)
}

const InstanceRow = memo(({ item, t }: { item: RegistryInstanceDto; t: TFunction }) => {
  const ready = item.targets.filter((target) => target.state === 'ready').length
  const state = (key: string) => t('registry.states.' + key)
  const mode = (key: string | null) => key && ['junction', 'symlink', 'copy'].includes(key)
    ? t('registry.modes.' + key)
    : t('unknown')

  return (
    <details className="registry-item" data-testid="registry-instance" data-path={item.path} data-state={item.state}>
      <summary className="registry-line">
        <ChevronRight size={15} />
        <div className="registry-main">
          <div className="registry-flags">
            <strong>{item.name}</strong>
            {item.managedId && <span>{t('registry.managed')}</span>}
            {item.registered && <span>{t('registry.registered')}</span>}
            <span>{t('registry.types.' + item.sourceType)}</span>
            {item.dirty && <span className="registry-warn">{t('registry.dirty')}</span>}
          </div>
          <code>{item.path}</code>
        </div>
        <div className="registry-health">
          <strong className={item.state === 'ready' ? 'registry-good' : 'registry-warn'}>{state(item.state)}</strong>
          {item.sourceState && item.sourceState !== 'ready' && (
            <span className="registry-warn">{t('registry.source')}: {state(item.sourceState)}</span>
          )}
          {item.targets.length > 0 && (
            <span className={ready < item.targets.length ? 'registry-warn' : ''}>
              {t('registry.targetCount', { ready, total: item.targets.length })}
            </span>
          )}
        </div>
      </summary>
      <div className="registry-detail">
        <dl>
          {item.centralPath && <><dt>{t('registry.central')}</dt><dd>{item.centralPath}</dd></>}
          {item.sourcePath && <><dt>{t('registry.source')}</dt><dd>{item.sourcePath} · {state(item.sourceState ?? 'unknown')}</dd></>}
          <dt>{t('registry.evidence')}</dt><dd>{t('registry.proof.' + item.evidence)}</dd>
          {item.repository && <><dt>{t('registry.repo')}</dt><dd>{item.repository}</dd></>}
          {item.subpath !== null && <><dt>{t('registry.folder')}</dt><dd>{item.subpath || '/'}</dd></>}
          {item.package && <><dt>{t('registry.package')}</dt><dd>{item.package}</dd></>}
          {item.revision && <><dt>{t('registry.revision')}</dt><dd>{item.revision}</dd></>}
          {item.dirty !== null && <><dt>{t('registry.workingTree')}</dt><dd>{t(item.dirty ? 'registry.dirty' : 'registry.clean')}</dd></>}
          <dt>{t('registry.owner')}</dt><dd>{t('registry.roles.' + item.ownership)}</dd>
          <dt>{t('registry.visibility')}</dt><dd>{t('registry.access.' + item.visibility)}</dd>
          <dt>{t('registry.permission')}</dt><dd>{t('registry.access.' + item.publishPermission)}</dd>
        </dl>
        {item.targets.length === 0 ? <span>{t('registry.noTargets')}</span> : item.targets.map((target) => (
          <div className="registry-target" key={JSON.stringify([target.tool, target.scope, target.path])}
            data-testid="registry-target" data-state={target.state}>
            <div className="registry-flags">
              <strong>{target.tool}</strong>
              <span>{target.scope === 'global' ? t('registry.global') : target.scope === 'project' ? t('registry.project') : target.scope}</span>
              <span>{t('registry.modesLabel', { recorded: mode(target.mode), actual: mode(target.actualMode) })}</span>
              <strong className={target.state === 'ready' ? 'registry-good' : 'registry-warn'}>{state(target.state)}</strong>
            </div>
            <code>{target.path}</code>
          </div>
        ))}
      </div>
    </details>
  )
})

const RegistryPage = ({ inventory, loading, onRegister, invokeTauri, t }: RegistryPageProps) => {
  const [query, setQuery] = useState('')
  const [issuesOnly, setIssuesOnly] = useState(false)
  const [root, setRoot] = useState('')
  const [results, setResults] = useState<RegistryListDto | null>(null)
  const [error, setError] = useState('')
  const [notice, setNotice] = useState<RegistryRegistrationDto | null>(null)
  const [working, setWorking] = useState(false)
  const pending = useRef(false)
  const busy = loading || working
  const instances = inventory?.instances
  const groups = useMemo(() => groupInstances(instances ?? [], query, issuesOnly), [instances, query, issuesOnly])
  const registered = new Set(instances?.filter((item) => item.registered).map((item) => item.path))

  useEffect(() => () => { pending.current = false }, [])

  const changeRoot = (value: string) => {
    setRoot(value)
    setResults(null)
    setError('')
    setNotice(null)
  }

  const run = async (action: 'pick' | 'scan' | 'register', path?: string) => {
    if (pending.current || loading) return
    pending.current = true
    setWorking(true)
    setNotice(null)
    setError('')
    try {
      if (action === 'pick') {
        const { open } = await import('@tauri-apps/plugin-dialog')
        if (!pending.current) return
        const selected = await open({ directory: true, multiple: false, title: t('registry.pick') })
        if (pending.current && typeof selected === 'string') changeRoot(selected)
      } else if (action === 'scan') {
        setResults(null)
        const found = await invokeTauri<RegistryListDto>('registry_scan', { root: root.trim() })
        if (pending.current) setResults(found)
      } else if (path) {
        const saved = await onRegister(path)
        if (pending.current && saved) setNotice(saved)
      }
    } catch {
      if (pending.current) setError('registry.errors.' + action)
    } finally {
      if (pending.current) setWorking(false)
      pending.current = false
    }
  }

  return (
    <div className="registry-page" data-testid="registry-page" aria-busy={busy}>
      <h1>{t('navRegistry')}</h1>
      <p>{t('registry.help')}</p>
      <section className="registry-scan">
        <div className="registry-line">
          <input className="search-input registry-main" data-testid="registry-root" value={root} disabled={busy}
            aria-label={t('registry.root')} placeholder={t('registry.root')}
            onChange={(event) => changeRoot(event.target.value)} />
          <button className="btn btn-secondary" type="button" data-testid="registry-pick" disabled={busy}
            onClick={() => void run('pick')}>
            <FolderOpen size={15} />{t('registry.pick')}
          </button>
          <button className="btn btn-primary" type="button" data-testid="registry-scan" disabled={busy || !root.trim()}
            onClick={() => void run('scan')}>{t('registry.scan')}</button>
        </div>
        {(busy || notice) && (
          <p role="status" data-testid="registry-status">
            {busy ? t('loading') : notice && t(notice.added ? 'registry.added' : 'registry.existing', { path: notice.instance.path })}
          </p>
        )}
        {error && <p role="alert" data-testid="registry-error">{t(error)}</p>}
        {results && (
          <div className="registry-results" data-testid="registry-results">
            <div className="registry-line">
              <strong className="registry-main">{t('registry.scanned', { count: results.instances.length, skipped: results.skipped })}</strong>
              <button className="btn btn-secondary" type="button" data-testid="registry-clear" disabled={busy}
                onClick={() => changeRoot(root)}>{t('registry.clear')}</button>
            </div>
            {results.truncated && <p className="registry-warn">{t('registry.truncated')}</p>}
            {results.instances.map((item) => (
              <div className="registry-line registry-result" data-testid="registry-result" data-path={item.path} key={item.path}>
                <div className="registry-main">
                  <strong>{item.name}</strong> · {t('registry.proof.' + item.evidence)}
                  <code>{item.path}</code>
                </div>
                <button type="button" className="btn btn-secondary" data-testid="registry-register"
                  disabled={busy || !inventory || item.state !== 'ready' || registered.has(item.path)}
                  onClick={() => void run('register', item.path)}>
                  {t(registered.has(item.path) ? 'registry.registered' : 'registry.register')}
                </button>
              </div>
            ))}
          </div>
        )}
      </section>

      {!inventory && !loading && <p role="alert" data-testid="registry-error">{t('registry.errors.list')}</p>}
      {inventory && (
        <section data-testid="registry-inventory">
          <div className="registry-line registry-toolbar">
            <strong>{t('registry.count', { total: inventory.instances.length, registered: registered.size })}</strong>
            <label className="search-container registry-main">
              <Search size={15} className="search-icon-abs" />
              <input className="search-input" data-testid="registry-search" value={query}
                aria-label={t('registry.search')} placeholder={t('registry.search')}
                onChange={(event) => setQuery(event.target.value)} />
            </label>
            <label>
              <input type="checkbox" checked={issuesOnly} onChange={(event) => setIssuesOnly(event.target.checked)} />
              {t('registry.issues', { count: inventory.instances.filter(needsAttention).length })}
            </label>
          </div>
          {groups.length === 0 && (
            <p className="empty">{t(inventory.instances.length ? 'registry.noMatches' : 'registry.empty')}</p>
          )}
          {groups.map(([key, items]) => (
            <div className="registry-group" key={key} data-testid="registry-group" data-group-key={items[0].groupKey ?? ''}>
              {items[0].groupKey && (
                <div className="registry-origin">
                  <GitBranch size={14} />
                  <span>{items[0].repository} · {items[0].subpath || '/'}</span>
                  {items.length > 1 && <strong>{t('registry.sameSource', { count: items.length })}</strong>}
                </div>
              )}
              {items.map((item) => <InstanceRow key={item.managedId ?? item.path} item={item} t={t} />)}
            </div>
          ))}
        </section>
      )}
    </div>
  )
}

export default memo(RegistryPage)
