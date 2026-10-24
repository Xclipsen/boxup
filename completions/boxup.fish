complete -c boxup -f
complete -c boxup -l config -r -F -d 'Configuration file'
complete -c boxup -l browse-config -r -F -d 'Browse descriptor'
complete -c boxup -s h -l help -d 'Show help'
complete -c boxup -s V -l version -d 'Show version'

complete -c boxup -n 'not __fish_seen_subcommand_from setup automation init backup status ui snapshots ls search versions restore restores mount umount diff prune check index config key audit' -a setup -d 'Open the guided setup'
complete -c boxup -n 'not __fish_seen_subcommand_from setup automation init backup status snapshots ls search versions restore restores mount umount diff prune check index config key audit' -a automation -d 'Manage automatic backups and indexing'
complete -c boxup -n 'not __fish_seen_subcommand_from setup automation init backup status snapshots ls search versions restore restores mount umount diff prune check index config key audit' -a init -d 'Initialize a verified new repository'
complete -c boxup -n 'not __fish_seen_subcommand_from setup automation init backup status snapshots ls search versions restore restores mount umount diff prune check index config key audit' -a backup -d 'Create a backup archive'
complete -c boxup -n 'not __fish_seen_subcommand_from setup automation init backup status ui snapshots ls search versions restore restores mount umount diff prune check index config key audit' -a status -d 'Show local backup status'
complete -c boxup -n 'not __fish_seen_subcommand_from setup automation init backup status ui snapshots ls search versions restore restores mount umount diff prune check index config key audit' -a ui -d 'Stable cache-only JSON interface'
complete -c boxup -n 'not __fish_seen_subcommand_from setup automation init backup status snapshots ls search versions restore restores mount umount diff prune check index config key audit' -a snapshots -d 'List snapshots'
complete -c boxup -n 'not __fish_seen_subcommand_from setup automation init backup status snapshots ls search versions restore restores mount umount diff prune check index config key audit' -a ls -d 'List archive contents'
complete -c boxup -n 'not __fish_seen_subcommand_from setup automation init backup status snapshots ls search versions restore restores mount umount diff prune check index config key audit' -a search -d 'Search the local index'
complete -c boxup -n 'not __fish_seen_subcommand_from setup automation init backup status snapshots ls search versions restore restores mount umount diff prune check index config key audit' -a versions -d 'Show cached versions of one path'
complete -c boxup -n 'not __fish_seen_subcommand_from setup automation init backup status snapshots ls search versions restore restores mount umount diff prune check index config key audit' -a restore -d 'Restore selected paths'
complete -c boxup -n 'not __fish_seen_subcommand_from setup automation init backup status snapshots ls search versions restore restores mount umount diff prune check index config key audit' -a restores -d 'List, undo, redo or discard in-place restores'
complete -c boxup -n 'not __fish_seen_subcommand_from setup automation init backup status snapshots ls search versions restore restores mount umount diff prune check index config key audit' -a mount -d 'Mount a snapshot'
complete -c boxup -n 'not __fish_seen_subcommand_from setup automation init backup status snapshots ls search versions restore restores mount umount diff prune check index config key audit' -a umount -d 'Unmount a snapshot'
complete -c boxup -n 'not __fish_seen_subcommand_from setup automation init backup status snapshots ls search versions restore restores mount umount diff prune check index config key audit' -a diff -d 'Compare snapshots'
complete -c boxup -n 'not __fish_seen_subcommand_from setup automation init backup status snapshots ls search versions restore restores mount umount diff prune check index config key audit' -a prune -d 'Apply retention policy'
complete -c boxup -n 'not __fish_seen_subcommand_from setup automation init backup status snapshots ls search versions restore restores mount umount diff prune check index config key audit' -a check -d 'Check repository integrity'
complete -c boxup -n 'not __fish_seen_subcommand_from setup automation init backup status snapshots ls search versions restore restores mount umount diff prune check index config key audit' -a index -d 'Manage the local index'
complete -c boxup -n 'not __fish_seen_subcommand_from setup automation init backup status snapshots ls search versions restore restores mount umount diff prune check index config key audit' -a config -d 'Validate or describe configuration'
complete -c boxup -n 'not __fish_seen_subcommand_from setup automation init backup status snapshots ls search versions restore restores mount umount diff prune check index config key audit' -a key -d 'Manage repository key export'
complete -c boxup -n 'not __fish_seen_subcommand_from setup automation init backup status snapshots ls search versions restore restores mount umount diff prune check index config key audit' -a audit -d 'Audit configured workloads'
complete -c boxup -n 'not __fish_seen_subcommand_from setup automation init backup status snapshots ls search versions restore restores mount umount diff prune check index config key audit help' -a help -d 'Show command help'

complete -c boxup -n '__fish_seen_subcommand_from backup' -a run
complete -c boxup -n '__fish_seen_subcommand_from automation' -a 'enable disable status'
complete -c boxup -n '__fish_seen_subcommand_from automation status' -l json
complete -c boxup -n '__fish_seen_subcommand_from status' -l json
complete -c boxup -n '__fish_seen_subcommand_from ui' -a 'status snapshots browse search versions'
complete -c boxup -n '__fish_seen_subcommand_from ui browse' -l offset -r
complete -c boxup -n '__fish_seen_subcommand_from ui browse' -l limit -r
complete -c boxup -n '__fish_seen_subcommand_from ui; and __fish_seen_subcommand_from browse' -l compare
complete -c boxup -n '__fish_seen_subcommand_from snapshots ls' -l json
complete -c boxup -n '__fish_seen_subcommand_from snapshots ls' -l live
complete -c boxup -n '__fish_seen_subcommand_from search' -l all-snapshots
complete -c boxup -n '__fish_seen_subcommand_from search; and not __fish_seen_subcommand_from ui' -l json
complete -c boxup -n '__fish_seen_subcommand_from versions; and not __fish_seen_subcommand_from ui' -l json
complete -c boxup -n '__fish_seen_subcommand_from restore' -l to -r -F
complete -c boxup -n '__fish_seen_subcommand_from restore' -l overwrite
complete -c boxup -n '__fish_seen_subcommand_from restore' -l sudo
complete -c boxup -n '__fish_seen_subcommand_from restore' -l in-place -d 'Replace the original paths, keeping previous versions'
complete -c boxup -n '__fish_seen_subcommand_from restore' -l yes -d 'Confirm --in-place without a prompt'
complete -c boxup -n '__fish_seen_subcommand_from restores; and not __fish_seen_subcommand_from undo redo discard' -a undo -d 'Put the previous versions back'
complete -c boxup -n '__fish_seen_subcommand_from restores; and not __fish_seen_subcommand_from undo redo discard' -a redo -d 'Apply an undone restore again'
complete -c boxup -n '__fish_seen_subcommand_from restores; and not __fish_seen_subcommand_from undo redo discard' -a discard -d 'Delete the kept versions'
complete -c boxup -n '__fish_seen_subcommand_from restores' -l json
complete -c boxup -n '__fish_seen_subcommand_from diff' -l json
complete -c boxup -n '__fish_seen_subcommand_from prune' -l dry-run
complete -c boxup -n '__fish_seen_subcommand_from check' -l verify-data
complete -c boxup -n '__fish_seen_subcommand_from index' -a refresh -d 'Refresh from the repository'
complete -c boxup -n '__fish_seen_subcommand_from index' -a compact -d 'Compact the local index offline'
complete -c boxup -n '__fish_seen_subcommand_from config' -a 'validate browse-descriptor'
complete -c boxup -n '__fish_seen_subcommand_from validate browse-descriptor' -l system-profile -r -F
complete -c boxup -n '__fish_seen_subcommand_from key' -a export
complete -c boxup -n '__fish_seen_subcommand_from export' -l to -r -F
complete -c boxup -n '__fish_seen_subcommand_from audit' -a docker
complete -c boxup -n '__fish_seen_subcommand_from docker' -l json
complete -c boxup -n '__fish_seen_subcommand_from docker' -l running
