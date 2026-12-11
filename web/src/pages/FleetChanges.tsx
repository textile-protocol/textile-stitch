import { useEffect, useState } from 'react'
import { api } from '../api'
import ChangeLog from '../components/ChangeLog'
import FleetHeader from '../components/FleetHeader'
import FleetTabs from '../components/FleetTabs'

/** `/changes`: every bot's parameter change log, merged, newest first. */
export default function FleetChanges() {
  const [bots, setBots] = useState<number | null>(null)
  useEffect(() => {
    api.fleet().then((f) => setBots(f.bots.length), () => setBots(null))
  }, [])
  return (
    <div className="space-y-4">
      <FleetHeader />
      <FleetTabs bots={bots} />
      <ChangeLog />
    </div>
  )
}
