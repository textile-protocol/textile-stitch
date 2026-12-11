import { Link } from 'react-router-dom'
import { allows, useProfile } from '../profile'
import { Button } from './ui'

/**
 * The Fleet pages' title row, shared by the Bots and Change log tabs so they
 * can't disagree. Add corridor shows only where the panel can add a bot: a
 * hosted panel refuses it, because the host's administrators add bots.
 */
export default function FleetHeader() {
  const canAddBot = allows(useProfile(), 'addBot')
  return (
    <div className="flex items-baseline justify-between gap-4">
      <h1 className="text-xl font-bold">Fleet</h1>
      {canAddBot && (
        <Link to="/add">
          <Button variant="primary">Add corridor</Button>
        </Link>
      )}
    </div>
  )
}
