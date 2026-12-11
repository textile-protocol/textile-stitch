import ModuleWorkspace from '../components/ModuleWorkspace'
import { usePerps } from '../usePerps'
import { showHedgeModule } from '../perps'
import { visibleBotModules } from '../moduleWorkspace'
import { useCallback, useEffect, useState } from 'react'
import { Link, useLocation, useNavigate, useParams, useSearchParams } from 'react-router-dom'
import { BOT_TABS, TAB_LABEL, botLabel, botPath, parseBotTab, type BotTab } from '../botRoutes'
import { ApiError, api } from '../api'
import {
  Banner,
  Button,
  Card,
  DangerZone,
  ErrorState,
  Loading,
  StatePill,
  Tag,
  VaultButton,
  Warnings,
} from '../components/ui'
import BotSwitcher from '../components/BotSwitcher'
import ComposeExportLink from '../components/ComposeExportLink'
import LogViewer from '../components/LogViewer'
import OneShotRunner from '../components/OneShotRunner'
import Permit2Allowances from '../components/Permit2Allowances'
import RawConfigEditor from '../components/RawConfigEditor'
import SettingsForm from '../components/SettingsForm'
import StitchDashboardEmbed from '../components/StitchDashboardEmbed'
import FundsTab from '../components/FundsTab'
import ChangeLog from '../components/ChangeLog'
import DesktopSwitches from '../components/DesktopSwitches'
import ReconnectTextile from '../components/ReconnectTextile'
import AgentIdentity from '../components/AgentIdentity'
import RfqOverrides from '../components/RfqOverrides'
import RenameBot from '../components/RenameBot'
import RemoveBotCard from '../components/RemoveBotCard'
import VersionRollback from '../components/VersionRollback'
import { Disclosure } from '../components/ModuleControls'
import DigestDeploy from '../components/DigestDeploy'
import { useProfile } from '../profile'
import PrivateBalance, { Dots } from '../components/PrivateBalance'
import { useBalancesHidden } from '../balancePrivacy'
import { dashboardWallet, fundsFromVault, textileVaultUrl } from '../capital'
import { imageLabel, shortAddress, shortImage, formatUsd, hostOf } from '../format'
import { totalUsd, unpricedSymbols, useFunding } from '../funding'
import { confirmRemovePlan } from '../removeBot'
import type { Bot, ConfigBody, Funding, MigrationResult, UpdatesStatus } from '../types'

/** Raw config and quote modules aren't editable on a hosted panel. */
const HOSTED_HIDDEN_TABS: readonly BotTab[] = ['config', 'modules']

export default function BotDetail() {
  const { name = '' } = useParams()
  const navigate = useNavigate()
  const [searchParams, setSearchParams] = useSearchParams()
  const perps = usePerps(name)
  const [bot, setBot] = useState<Bot | null>(null)
  const visibleModules = visibleBotModules({
    quoteModulesEnabled: bot?.config?.modulesEnabled ?? false,
    hedge: perps.view,
    hedgeUnavailable: Boolean(perps.error),
    hedgeSetup: searchParams.get('hedge') === 'setup',
  }, Date.now())
  const hedgeVisible = Boolean(perps.error) || showHedgeModule(perps.view, Date.now())
  // The wallet's balances, priced. Owned here rather than by the Funds tab
  // because the header shows the total on every tab, and one poll is enough
  // for both.
  const { funding, refresh: refreshFunding } = useFunding(name)
  const [error, setError] = useState<string | null>(null)
  // The wizard redirects here with what it just did, so its confirmation survives
  // the navigation.
  const handoff = useLocation().state as {
    note?: string
    needsPermit2?: boolean
  } | null
  const [note, setNote] = useState<string | null>(handoff?.note ?? null)
  // Bumped after a successful approve so the allowance rows re-read the chain
  // instead of still showing what was missing a moment ago.
  const [approvedAt, setApprovedAt] = useState(0)
  const [showPermit2Banner, setShowPermit2Banner] = useState(
    () => !!handoff?.needsPermit2,
  )
  const [busy, setBusy] = useState<string | null>(null)
  // Bumped whenever this page starts, stops, restarts or replaces the container,
  // so an open log tail re-attaches to whatever is running now.
  const [containerChanges, setContainerChanges] = useState(0)
  const containerChanged = () => setContainerChanges((n) => n + 1)
  // Hosted panels refuse these server-side; hide them so nobody tries.
  const hosted = useProfile() === 'hosted'
  // After create, land on Tools so Approve allowances is the next obvious step.
  // Tab lives in `?tab=` so switching bots from the title keeps the same section.
  const fallbackTab: BotTab = handoff?.needsPermit2 ? 'tools' : 'funds'
  const requestedTab = parseBotTab(searchParams.get('tab'), fallbackTab)
  const hiddenTab = hosted && HOSTED_HIDDEN_TABS.includes(requestedTab)
  const tab =
    hiddenTab || (requestedTab === 'modules' && bot && !visibleModules.length && !perps.loading)
      ? fallbackTab
      : requestedTab
  const [updates, setUpdates] = useState<UpdatesStatus | null>(null)

  useEffect(() => {
    const raw = searchParams.get('tab')
    if (raw === tab) return
    setSearchParams(
      (prev) => {
        const next = new URLSearchParams(prev)
        next.set('tab', tab)
        return next
      },
      { replace: true },
    )
  }, [searchParams, setSearchParams, tab])

  const load = useCallback(async (signal?: { cancelled: boolean }) => {
    try {
      const next = await api.bot(name)
      if (signal?.cancelled) return
      setBot(next)
      setError(null)
    } catch (e) {
      if (signal?.cancelled) return
      setError(e instanceof ApiError ? e.message : String(e))
    }
  }, [name])

  const loadUpdates = useCallback(async () => {
    // Hosted bots move only to a digest the operator names, so there is no
    // registry check to show.
    if (hosted) return
    try {
      setUpdates(await api.updates())
    } catch {
      // Offline registry checks are soft — don't drown the detail page.
      setUpdates(null)
    }
  }, [hosted])

  useEffect(() => {
    const signal = { cancelled: false }
    void load(signal)
    void loadUpdates()
    return () => {
      signal.cancelled = true
    }
  }, [load, loadUpdates])

  const botUpdate = updates?.bots.find((b) => b.name === name)
  const updateAvailable = botUpdate?.updateAvailable ?? false
  // Pins keep an Update button even when no newer digest was detected.
  const canUpdate = botUpdate?.canUpdate ?? updateAvailable

  async function act(
    what: 'start' | 'stop' | 'restart' | 'recreate' | 'update',
    target = name,
  ) {
    if (
      what === 'recreate' &&
      !window.confirm(
        `Recreate ${target}'s container? It's replaced with a fresh one on the current image, using the same config directory.`,
      )
    ) {
      return
    }
    if (what === 'update') {
      if (bot?.canMigrate || bot?.layout === 'flat-files') {
        setError(
          `${target} still uses the flat layout. Migrate first so the nonce ledger isn't lost on recreate.`,
        )
        return
      }
      if (
        !window.confirm(
          `Update ${target} to ${updates?.bot.targetImage ?? 'the panel bot image'}?\n\nThe container is recreated (brief gap in quoting). Config and key stay.`,
        )
      ) {
        return
      }
    }
    setBusy(what)
    setError(null)
    try {
      const res =
        what === 'update' ? await api.updateBot(target) : await api[what](target)
      // Stopping a sibling to unblock approval returns *that* bot. Keep this
      // page on the selected one and re-read so canApprove can flip.
      setBot(target === name ? res.bot : await api.bot(name))
      if (target === name) containerChanged()
      setNote(res.message)
      void loadUpdates()
    } catch (e) {
      setError(e instanceof ApiError ? e.message : String(e))
    } finally {
      setBusy(null)
    }
  }

  async function remove() {
    const plan = confirmRemovePlan({
      name,
      hasContainer: !!bot?.container,
    })
    if (!plan) return

    setBusy('remove')
    setError(null)
    try {
      const res = await api.remove(name, plan.deleteConfig)
      navigate('/', { state: { note: res.message } })
    } catch (e) {
      setError(e instanceof ApiError ? e.message : String(e))
      setBusy(null)
    }
  }

  // Never paint the previous bot while the URL name has moved on. The
  // dashboard iframe in particular will keep the old document if we do.
  if (bot && bot.name !== name) {
    if (error) return <ErrorState error={error} onRetry={() => void load()} />
    return <Loading what={name} />
  }
  if (!bot && error) return <ErrorState error={error} onRetry={() => void load()} />
  if (!bot) return <Loading what={name} />

  // A vault maker has nothing for this page to approve: Permit2 pulls from the
  // OperatorVault, which approved both legs in its constructor, and the operator
  // key only signs. Its wallet allowances would read "not approved" forever and
  // Approve would grant permission on tokens it never spends — so the allowance
  // card, the handoff banner and the Approve action all stay hidden.
  const vaultFunded = fundsFromVault(bot.config)
  const vaultUrl = textileVaultUrl(bot.config)

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center gap-3">
        <Link to="/" className="text-sm text-muted hover:text-ink">
          ← Fleet
        </Link>
        <BotSwitcher name={bot.name} label={botLabel(bot)} />
        <RenameBot bot={bot} onRenamed={setBot} />
        <StatePill state={bot.state} status={bot.status} venue={bot.config?.venue} />
        {updateAvailable && <Tag>update available</Tag>}
      </div>

      {canUpdate &&
        (bot.canMigrate || bot.layout === 'flat-files' ? (
          <Banner tone="warning">
            {updateAvailable ? (
              <>
                A newer stitch image is available (
                {shortImage(updates?.bot.targetImage ?? null)}), but this bot still
                uses the flat layout. Migrate first so updating doesn't lose the
                slot-nonce ledger.
              </>
            ) : (
              <>
                This bot is on a pinned image. Migrate first so updating to{' '}
                {shortImage(updates?.bot.targetImage ?? null)} doesn't lose the
                slot-nonce ledger.
              </>
            )}
          </Banner>
        ) : updateAvailable ? (
          <Banner tone="info">
            A newer stitch image is available ({shortImage(updates?.bot.targetImage ?? null)}
            ). Update recreates this bot on that image; config stays on disk.
          </Banner>
        ) : (
          <Banner tone="info">
            This bot is on a pinned image (
            {imageLabel(bot.image, bot.version)}). Update moves it to{' '}
            {shortImage(updates?.bot.targetImage ?? null)}; config stays on disk.
          </Banner>
        ))}

      {error && (
        <Banner tone="danger" onDismiss={() => setError(null)}>
          {error}
        </Banner>
      )}
      {note && (
        <Banner tone="success" onDismiss={() => setNote(null)}>
          {note}
        </Banner>
      )}

      {showPermit2Banner && !vaultFunded && (
        <Banner tone="warning" onDismiss={() => setShowPermit2Banner(false)}>
          <div className="space-y-2">
            <p>
              <strong>Permit2 approval required.</strong> This bot cannot trade
              until its operator wallet approves Permit2 for each input token.
              That is a one-time on-chain step and needs a little native gas on
              the wallet (for the approval transactions).
            </p>
            <p>
              Open{' '}
              <Link
                to={botPath(name, 'tools')}
                replace
                className="font-bold underline hover:no-underline"
              >
                Tools → Approve allowances
              </Link>
              , then dry-run, then Start.
            </p>
          </div>
        </Banner>
      )}

      <Card>
        {/* The number an operator opens this page for. Everything in the
            wallet, in dollars, large, before any button. */}
        <div className="mb-4">
          <p className="text-xs uppercase tracking-wide text-faint">{hedgeVisible ? (vaultFunded ? 'Vault and signer value' : 'Wallet value') : 'Total value'}</p>
          <TotalValue funding={funding} />
          {/* What holds it, right under the number: the address an operator
              copies most, so it does not live in a grid cell. For a vault
              maker that is the vault — the money is there, not on the key
              that signs for it, and saying otherwise sends people to an
              explorer page showing nothing. */}
          <div className="mt-1 flex flex-wrap items-center gap-3 text-sm">
            {vaultFunded ? (
              <>
                {vaultUrl && <VaultButton href={vaultUrl} />}
                <AddressLink
                  address={bot.config?.vaultAddress ?? ''}
                  explorerUrl={bot.config?.vaultExplorerUrl ?? null}
                />
              </>
            ) : (
              <>
                <OperatorAddress config={bot.config} />
                {bot.config?.explorerUrl && (
                  <a
                    className="text-xs text-accent underline"
                    href={bot.config.explorerUrl}
                    target="_blank"
                    rel="noreferrer"
                  >
                    View on {hostOf(bot.config.explorerUrl) ?? 'explorer'}
                  </a>
                )}
              </>
            )}
          </div>
          {vaultFunded && (
            <div className="mt-1 flex flex-wrap items-center gap-2 text-xs text-muted">
              <span>signed by</span>
              <OperatorAddress config={bot.config} />
            </div>
          )}
        </div>

        {/*
          The everyday buttons only: Stop/Start, Restart, and Update when there
          is one. Recreate and Remove live under Tools, where a wrong click
          costs a second look rather than a bot. A 2-col grid on mobile, one
          wrapping row from sm up.
        */}
        <div className="flex flex-col gap-2 sm:flex-row sm:flex-wrap sm:items-center">
          <div className="grid grid-cols-2 gap-2 sm:flex sm:flex-wrap sm:items-center [&_button]:w-full sm:[&_button]:w-auto">
            {bot.container ? (
              <>
                {bot.canStop ? (
                  <Button
                    busy={busy === 'stop'}
                    onClick={() => void act('stop')}
                    title="Sends SIGTERM and waits, so the bot finishes its tick and cancels cleanly"
                  >
                    Stop
                  </Button>
                ) : (
                  <Button busy={busy === 'start'} onClick={() => void act('start')}>
                    Start
                  </Button>
                )}
                {/*
                  Same precondition as Stop: there has to be a process to bounce.
                  `docker restart` on a stopped container starts it, so an enabled
                  Restart next to Start is a second Start wearing the wrong label.
                */}
                <Button
                  busy={busy === 'restart'}
                  disabled={!bot.canStop}
                  onClick={() => void act('restart')}
                  title={
                    bot.canStop
                      ? 'Stop and start it again, with the full tick grace period'
                      : `${bot.name} is ${bot.state} — there is nothing to restart. Use Start.`
                  }
                >
                  Restart
                </Button>
                {!hosted && canUpdate && !bot.canMigrate && bot.layout !== 'flat-files' && (
                  <Button
                    variant="primary"
                    busy={busy === 'update'}
                    onClick={() => void act('update')}
                    title={`Pull ${updates?.bot.targetImage} and recreate this bot on it`}
                  >
                    Update
                  </Button>
                )}
              </>
            ) : hosted ? (
              <Tag>no container</Tag>
            ) : (
              <>
                <Tag>no container</Tag>
                {/*
                  Config is on disk but no container: the wizard failed mid-create,
                  or someone removed the container and kept the files. Recreate is
                  the only recovery, so it stays up here for that case alone; the
                  everyday copy of it lives under Tools.
                */}
                <Button
                  busy={busy === 'recreate'}
                  onClick={() => void act('recreate')}
                  title="Build a container from the config already on disk"
                >
                  Recreate
                </Button>
              </>
            )}
          </div>
        </div>

        {/* The desktop app's own switches, when there is one. The two things
            that keep a laptop-hosted bot alive, next to the buttons that run
            it, rather than in a menu the operator has to know exists. */}
        <div className="mt-3">
          <DesktopSwitches />
        </div>
      </Card>

      {bot.warnings.length > 0 && (
        <Card title="Warnings">
          <Warnings warnings={bot.warnings} />
        </Card>
      )}

      {!hosted && (
        <MigrationPrompt
          bot={bot}
          onMigrated={(next) => {
            setBot(next)
            containerChanged()
          }}
        />
      )}

      {/*
        Five labels don't fit a phone width. Scroll horizontally in a clipped
        strip (not the page) so they stay one line; overflow-y-hidden is
        required because overflow-x:auto otherwise computes overflow-y to
        auto and the strip pans vertically on touch. A right-edge fade
        hints that more tabs sit off-screen.
      */}
      <div className="relative">
        <nav
          className="flex flex-nowrap gap-x-0.5 overflow-x-auto overflow-y-hidden overscroll-x-contain [touch-action:pan-x_pan-y] border-b border-line-soft [scrollbar-width:none] [-ms-overflow-style:none] sm:gap-x-1 [&::-webkit-scrollbar]:hidden"
          aria-label="Bot sections"
        >
          {BOT_TABS.filter(
            (t) =>
              (t !== 'modules' || visibleModules.length > 0) &&
              !(hosted && HOSTED_HIDDEN_TABS.includes(t)),
          ).map((t) => (
            <Link
              key={t}
              to={botPath(name, t)}
              replace
              aria-current={tab === t ? 'page' : undefined}
              className={`-mb-px shrink-0 border-b-2 px-2.5 py-2 text-xs font-bold transition sm:px-3 sm:text-sm ${
                tab === t
                  ? 'border-accent text-ink'
                  : 'border-transparent text-muted hover:text-ink'
              }`}
            >
              {TAB_LABEL[t]}
            </Link>
          ))}
        </nav>
        <div
          aria-hidden
          className="pointer-events-none absolute inset-y-0 right-0 w-8 bg-gradient-to-l from-canvas to-transparent sm:hidden"
        />
      </div>

      {tab === 'modules' && (
        <ModuleWorkspace
          key={name}
          ids={visibleModules}
          bot={bot}
          perps={perps}
          funding={funding}
        />
      )}

      {tab === 'settings' &&
        (bot.editable ? (
          <SettingsForm
            bot={bot}
            perps={perps}
            onSaved={(message) => {
              setNote(message)
              void load()
            }}
          />
        ) : (
          <Banner tone="warning">
            The panel can see this bot but won't write its config. The warnings above
            say why.
          </Banner>
        ))}

      {tab === 'config' && (
        <Card>
          <RawConfigEditor
            bot={bot.name}
            running={bot.running}
            onSaved={(message) => {
              setNote(message)
              void load()
            }}
          />
        </Card>
      )}

      {tab === 'logs' && (
        <Card title="Logs">
          <LogViewer bot={bot.name} live={bot.canStop} attachKey={containerChanges} />
        </Card>
      )}

      {tab === 'changes' && <ChangeLog bot={name} />}

      {tab === 'tools' && hosted && (
        <Card title="Update or roll back">
          <DigestDeploy
            bot={bot}
            onDeployed={(message) => {
              setNote(message)
              containerChanged()
              void load()
            }}
          />
        </Card>
      )}

      {tab === 'tools' && !hosted && (
        <>
          {/*
            Above the runs: what needs approving is the thing an operator came
            here to find out, and it decides whether they press the button at
            all. A vault maker has no such question — see `vaultFunded`.
          */}
          {!vaultFunded && (
            <Card title="Permit2 allowances">
              <Permit2Allowances
                bot={bot.name}
                refreshKey={approvedAt}
                custodyApprovals={bot.custodyApprovals}
              />
            </Card>
          )}
          <Card title="One-off runs">
            <OneShotRunner
              bot={bot.name}
              canApprove={bot.canApprove}
              approveBlockedReason={bot.approveBlockedReason}
              approveBlockedBy={bot.approveBlockedBy}
              showApprove={!vaultFunded}
              highlightPermit2={showPermit2Banner && !vaultFunded}
              onApproved={() => {
                setShowPermit2Banner(false)
                setApprovedAt((n) => n + 1)
              }}
              onStopForApproval={(target) => void act('stop', target)}
            />
          </Card>
          {/*
            After the one-off runs, and collapsed: it's the recovery tool for a
            bad release, not something to reach for on the way past.
          */}
          <Disclosure title="Roll back to an earlier version">
            <VersionRollback
              bot={bot}
              onRolledBack={(message) => {
                setNote(message)
                containerChanged()
                void load()
                void loadUpdates()
              }}
            />
          </Disclosure>
          <Card title="Textile connection">
            <div className="space-y-4">
              <ReconnectTextile bot={bot.name} onDone={() => void load()} />
              <RfqOverrides bot={bot.name} onSaved={() => void load()} />
            </div>
          </Card>
          {/*
            Optional, and nothing about quoting needs it, so it sits after the
            cards an operator comes here for and before the danger zone.
          */}
          <AgentIdentity
            bot={bot.name}
            vault={bot.config?.vaultAddress ?? null}
            onStop={(target) => void act('stop', target)}
          />
          <DangerZone>
            {bot.container && (
              <Card title="Recreate the container">
                <p className="text-sm text-muted">
                  Throws the container away and builds a new one from the config and key
                  on disk, on the current bot image. Config, key and money stay. Use it
                  when the container is wedged or to pick up a new image; brief gap in
                  quoting.
                </p>
                <div className="mt-3">
                  <Button busy={busy === 'recreate'} onClick={() => void act('recreate')}>
                    Recreate
                  </Button>
                </div>
              </Card>
            )}
            {/*
              Last, and gated: Remove deletes the private key, and the key is the
              only way to reach whatever the wallet holds. Below the floor it is a
              cleanup; above it, it is losing money with a confirm dialog in front.
            */}
            <RemoveBotCard
              funding={funding}
              hasContainer={!!bot.container}
              busy={busy === 'remove'}
              onRemove={() => void remove()}
            />
          </DangerZone>
        </>
      )}

      {/* Mounted on every tab, shown on one: a withdraw streams from a
          one-shot that keeps running if the browser lets go, so the stream
          (and its result) has to survive a look at Logs. */}
      <div className={tab === 'funds' ? '' : 'hidden'}>
        <FundsTab
          bot={bot}
          canWithdraw={!hosted}
          showAllowances={hosted}
          funding={funding}
          busy={busy}
          onStop={(target) => void act('stop', target)}
          onStart={() => void act('start')}
          onWithdrew={() => {
            void load()
            refreshFunding()
          }}
        />
      </div>

      {tab === 'dashboard' && (
        <StitchDashboardEmbed
          key={name}
          botName={name}
          wallet={dashboardWallet(bot.config)}
        />
      )}
    </div>
  )
}

/** The headline number. Clicking it masks every balance in the panel, the
 * same switch as the fleet list; a dash stays a dash, since "not read" isn't
 * a balance. */
function TotalValue({ funding }: { funding: Funding | null }) {
  const [hidden, toggle] = useBalancesHidden()
  const size = 'text-3xl font-bold tracking-tight sm:text-4xl'
  const total = totalUsd(funding)
  if (total === null) return <span className={`text-faint ${size}`}>—</span>
  const unpriced = unpricedSymbols(funding)
  return (
    <span className="flex flex-wrap items-center">
      <PrivateBalance
        hidden={hidden}
        onToggle={toggle}
        masked={<Dots size="lg" />}
        title="Total value, in dollars"
        icon="lg"
        align="start"
      >
        <span className={`tabular-nums ${size}`}>{formatUsd(total)}</span>
      </PrivateBalance>
      {unpriced.length > 0 && (
        <span className="ml-2 text-xs text-warning" title={`Not priced: ${unpriced.join(', ')}`}>
          + unpriced {unpriced.join(', ')}
        </span>
      )}
    </span>
  )
}

/**
 * Short operator address, with a copy button for the full one. A hot wallet with
 * a known explorer becomes a link to that address page. MPC signers stay plain text.
 */
function OperatorAddress({ config }: { config: ConfigBody | null }) {
  if (!config?.operatorAddress) return '—'
  return (
    <AddressLink
      address={config.operatorAddress}
      explorerUrl={config.signer === 'hot-wallet' ? config.explorerUrl : null}
    />
  )
}

/** Shortened address + copy button, linked to the explorer when there is one. */
function AddressLink({
  address,
  explorerUrl,
}: {
  address: string
  explorerUrl: string | null
}) {
  const text = shortAddress(address)
  return (
    <span className="inline-flex items-center gap-1.5">
      {explorerUrl ? (
        <a
          href={explorerUrl}
          target="_blank"
          rel="noreferrer"
          title={address}
          className="underline hover:text-ink"
        >
          {text}
        </a>
      ) : (
        <span title={address}>{text}</span>
      )}
      <CopyAddressButton address={address} />
    </span>
  )
}

/**
 * The row shows a shortened address, so copying the real one otherwise means
 * digging it out of the config. One click, then a checkmark for two seconds.
 */
function CopyAddressButton({ address }: { address: string }) {
  const [copied, setCopied] = useState(false)

  useEffect(() => {
    if (!copied) return
    const timer = window.setTimeout(() => setCopied(false), 2000)
    return () => clearTimeout(timer)
  }, [copied])

  async function copy() {
    try {
      await navigator.clipboard.writeText(address)
      setCopied(true)
    } catch {
      setCopied(false)
    }
  }

  const label = copied ? 'Copied' : 'Copy address'
  return (
    <button
      type="button"
      onClick={() => void copy()}
      title={label}
      aria-label={label}
      className="shrink-0 rounded p-0.5 text-faint transition hover:bg-hover hover:text-ink"
    >
      {copied ? <CheckIcon /> : <CopyIcon />}
    </button>
  )
}

function CopyIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 14 14" fill="none" aria-hidden className="block">
      <rect
        x="5"
        y="5"
        width="7.5"
        height="7.5"
        rx="1.5"
        stroke="currentColor"
        strokeWidth="1.3"
      />
      <path
        d="M9 3.25V2.75A1.25 1.25 0 0 0 7.75 1.5h-5A1.25 1.25 0 0 0 1.5 2.75v5A1.25 1.25 0 0 0 2.75 9h.5"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinecap="round"
      />
    </svg>
  )
}

function CheckIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 14 14" fill="none" aria-hidden className="block">
      <path
        d="m2.75 7.5 3 3 5.5-6"
        stroke="currentColor"
        strokeWidth="1.5"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  )
}

/**
 * The layout fix.
 *
 * A bot whose compose file mounts only the two config files keeps its slot-nonce
 * ledger inside the container, so recreating it starts nonces over and the next
 * orders it signs collide with ones already on the book. Migrating moves the files
 * into a per-bot directory that stays on the host.
 */
function MigrationPrompt({
  bot,
  onMigrated,
}: {
  bot: Bot
  onMigrated: (bot: Bot) => void
}) {
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [result, setResult] = useState<MigrationResult | null>(null)
  // Set when the server refused because it couldn't read the ledger, which is the
  // only situation where the accept-the-loss button should exist at all.
  const [ledgerReadFailed, setLedgerReadFailed] = useState(false)

  if (result) {
    return (
      <Card title="Layout migrated">
        <div className="space-y-3">
          <Banner tone={result.ledgerLoss ? 'warning' : 'success'}>
            {result.message}
          </Banner>
          {result.ledgerLoss && <Banner tone="warning">{result.ledgerLoss}</Banner>}
          <p className="text-sm text-muted">
            Moved {result.movedFiles.join(', ') || 'nothing'}
            {result.ledgersRecovered.length > 0 &&
              `; recovered ${result.ledgersRecovered.join(', ')}`}
            . {result.started ? 'The bot is running again.' : 'The bot is stopped.'}
          </p>
        </div>
      </Card>
    )
  }

  if (bot.layout !== 'flat-files') return null

  return (
    <Card title="This bot's nonce ledger isn't on the host">
      <div className="space-y-3">
        <p className="text-sm text-muted">
          Its compose service mounts <code>stitch.toml</code> and the key as
          individual files, so the slot-nonce ledger lives inside the container.
          Recreating or upgrading the container throws that ledger away, and the bot
          restarts its nonces — orders still resting on the book then collide with
          the new ones.
        </p>
        <p className="text-sm text-muted">
          Migrating stops the bot, moves its config and key into a directory under
          the panel's bots root, copies the existing ledger out of the container, and
          starts it again on the same image. Expect a gap in quoting of a few
          seconds.
        </p>

        {!bot.canMigrate && bot.migrateBlockedReason && (
          <Banner tone="warning">{bot.migrateBlockedReason}</Banner>
        )}
        {error && <Banner tone="danger">{error}</Banner>}

        <Button
          variant="primary"
          busy={busy}
          disabled={!bot.canMigrate}
          onClick={async () => {
            if (
              !window.confirm(
                `Migrate ${bot.name} to the per-bot directory layout? It stops and restarts once.`,
              )
            ) {
              return
            }
            setBusy(true)
            setError(null)
            try {
              const res = await api.migrate(bot.name)
              setResult(res)
              onMigrated(res.bot)
            } catch (e) {
              setError(e instanceof ApiError ? e.message : String(e))
              // The server rolled back and left the bot as it was, so a retry is
              // free. Offer it inline rather than making the operator guess.
              setLedgerReadFailed(
                e instanceof ApiError && e.message.includes('accept ledger loss'),
              )
            } finally {
              setBusy(false)
            }
          }}
        >
          Migrate this bot
        </Button>

        {/*
          Only after a failed read, and only as a second, separate click: the first
          attempt already rolled back, so the ledger is still in the container and a
          retry is the right move for anything transient. This is for the case that
          never will read — a custom image with no run directory, or one too large to
          pull through the archive API.
        */}
        {ledgerReadFailed && (
          <Button
            busy={busy}
            onClick={async () => {
              if (
                !window.confirm(
                  `Migrate ${bot.name} without its nonce ledger? Any orders it has live right now stay on the book until they expire — it won't be able to replace them.`,
                )
              ) {
                return
              }
              setBusy(true)
              setError(null)
              try {
                const res = await api.migrate(bot.name, true)
                setResult(res)
                onMigrated(res.bot)
              } catch (e) {
                setError(e instanceof ApiError ? e.message : String(e))
              } finally {
                setBusy(false)
              }
            }}
          >
            Migrate without the ledger
          </Button>
        )}

        <p className="text-xs text-faint">
          Your compose file still describes the old layout. Update it from{' '}
          <ComposeExportLink className="underline">
            the generated compose export
          </ComposeExportLink>{' '}
          once you're done migrating, or compose will recreate the old mounts on the
          next <code>up</code>.
        </p>
      </div>
    </Card>
  )
}
