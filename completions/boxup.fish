# Positional words after `boxup`, skipping options and their values.
function __boxup_words
    set -l tokens (commandline -opc)
    set -e tokens[1]
    set -l skip 0
    for token in $tokens
        if test $skip -eq 1
            set skip 0
            continue
        end
        switch $token
            case --config --browse-config --to --out --identity --recipients-file --system-profile --offset --limit --sample --max-bytes --from-home
                set skip 1
            case '-*'
                continue
            case '*'
                echo $token
        end
    end
end

# True when the positional words are exactly the arguments.
function __boxup_is
    set -l words (__boxup_words)
    test (count $words) -eq (count $argv); or return 1
    for index in (seq (count $argv))
        test "$words[$index]" = "$argv[$index]"; or return 1
    end
end

# True when the positional words start with the arguments.
function __boxup_in
    set -l words (__boxup_words)
    test (count $words) -ge (count $argv); or return 1
    for index in (seq (count $argv))
        test "$words[$index]" = "$argv[$index]"; or return 1
    end
end

set -l boxup_commands setup automation init backup status ui snapshots ls search versions restore restores items mount umount diff prune check rehearse index config key audit doctor recovery packages help

complete -c boxup -f
complete -c boxup -l config -r -F -d 'Configuration file'
complete -c boxup -l browse-config -r -F -d 'Browse descriptor'
complete -c boxup -s h -l help -d 'Show help'
complete -c boxup -n '__boxup_is' -s V -l version -d 'Show version'

complete -c boxup -n '__boxup_is' -a setup -d 'Open the guided setup'
complete -c boxup -n '__boxup_is' -a automation -d 'Manage automatic backups and indexing'
complete -c boxup -n '__boxup_is' -a init -d 'Initialize a verified new repository'
complete -c boxup -n '__boxup_is' -a backup -d 'Create a backup archive'
complete -c boxup -n '__boxup_is' -a status -d 'Show local backup status'
complete -c boxup -n '__boxup_is' -a ui -d 'Stable cache-only JSON interface'
complete -c boxup -n '__boxup_is' -a snapshots -d 'List snapshots'
complete -c boxup -n '__boxup_is' -a ls -d 'List archive contents'
complete -c boxup -n '__boxup_is' -a search -d 'Search the local index'
complete -c boxup -n '__boxup_is' -a versions -d 'Show cached versions of one path'
complete -c boxup -n '__boxup_is' -a restore -d 'Restore selected paths as a copy or in place'
complete -c boxup -n '__boxup_is' -a restores -d 'List, undo, redo or discard in-place restores'
complete -c boxup -n '__boxup_is' -a items -d 'List, plan or restore restore items'
complete -c boxup -n '__boxup_is' -a mount -d 'Mount a snapshot'
complete -c boxup -n '__boxup_is' -a umount -d 'Unmount a snapshot'
complete -c boxup -n '__boxup_is' -a diff -d 'Compare snapshots'
complete -c boxup -n '__boxup_is' -a prune -d 'Apply retention policy'
complete -c boxup -n '__boxup_is' -a check -d 'Check repository integrity'
complete -c boxup -n '__boxup_is' -a rehearse -d 'Restore a sample and compare it with live files'
complete -c boxup -n '__boxup_is' -a index -d 'Manage the local index'
complete -c boxup -n '__boxup_is' -a config -d 'Validate or describe configuration'
complete -c boxup -n '__boxup_is' -a key -d 'Manage repository key export'
complete -c boxup -n '__boxup_is' -a audit -d 'Audit workloads and backup sources'
complete -c boxup -n '__boxup_is' -a doctor -d 'Run read-only health checks'
complete -c boxup -n '__boxup_is' -a recovery -d 'Manage encrypted recovery bundles'
complete -c boxup -n '__boxup_is' -a packages -d 'Compare archived package lists'
complete -c boxup -n '__boxup_is' -a help -d 'Show command help'
complete -c boxup -n '__boxup_is help' -a "$boxup_commands"

complete -c boxup -n '__boxup_is automation' -a 'enable disable status'
complete -c boxup -n '__boxup_in automation status' -l json -d 'Print JSON'
complete -c boxup -n '__boxup_is backup' -a run
complete -c boxup -n '__boxup_in status' -l json -d 'Print JSON'
complete -c boxup -n '__boxup_in doctor' -l json -d 'Print JSON'

complete -c boxup -n '__boxup_is ui' -a status -d 'Cached status'
complete -c boxup -n '__boxup_is ui' -a snapshots -d 'Cached snapshots'
complete -c boxup -n '__boxup_is ui' -a browse -d 'One cached directory page'
complete -c boxup -n '__boxup_is ui' -a search -d 'Cached search results'
complete -c boxup -n '__boxup_is ui' -a versions -d 'Cached versions of one path'
complete -c boxup -n '__boxup_is ui' -a items -d 'Cached restore items'
complete -c boxup -n '__boxup_in ui browse' -l offset -r -d 'First entry'
complete -c boxup -n '__boxup_in ui browse' -l limit -r -d 'Entries per page'
complete -c boxup -n '__boxup_in ui browse' -l compare -d 'Compare with live metadata below $HOME'
complete -c boxup -n '__boxup_in ui search' -l all-snapshots -d 'Search every cached snapshot'
complete -c boxup -n '__boxup_in ui search' -l offset -r -d 'First result'
complete -c boxup -n '__boxup_in ui search' -l limit -r -d 'Results per page'
complete -c boxup -n '__boxup_is ui versions' -F

complete -c boxup -n '__boxup_in snapshots; or __boxup_in ls' -l json -d 'Print JSON'
complete -c boxup -n '__boxup_in snapshots; or __boxup_in ls' -l live -d 'Query the live repository'
complete -c boxup -n '__boxup_in search' -l all-snapshots -d 'Search every cached snapshot'
complete -c boxup -n '__boxup_in search' -l json -d 'Print JSON'
complete -c boxup -n '__boxup_in versions' -l json -d 'Print JSON'
complete -c boxup -n '__boxup_is versions' -F

complete -c boxup -n '__boxup_in restore' -l to -r -F -d 'New or empty destination directory'
complete -c boxup -n '__boxup_in restore' -l in-place -d 'Replace the original paths, keeping previous versions'
complete -c boxup -n '__boxup_in restore' -l yes -d 'Confirm --in-place without a prompt'
complete -c boxup -n '__boxup_in restore' -l from-home -r -d 'Archived home to map into your home (administrator)'
complete -c boxup -n '__boxup_in restore' -l overwrite -d 'Emergency root merge'
complete -c boxup -n '__boxup_in restore' -l sudo -d 'Confirm the emergency root merge'
complete -c boxup -n '__boxup_in restore; and not __boxup_is restore' -F

complete -c boxup -n '__boxup_is restores' -a undo -d 'Put the previous versions back'
complete -c boxup -n '__boxup_is restores' -a redo -d 'Apply an undone restore again'
complete -c boxup -n '__boxup_is restores' -a discard -d 'Delete the kept versions'
complete -c boxup -n '__boxup_in restores' -l json -d 'Print JSON'

complete -c boxup -n '__boxup_is items' -a list -d 'Suggest items of a cached snapshot'
complete -c boxup -n '__boxup_is items' -a plan -d 'Show what restoring an item would change'
complete -c boxup -n '__boxup_is items' -a restore -d 'Restore an item in place'
complete -c boxup -n '__boxup_in items list; or __boxup_in items plan; or __boxup_in items restore' -l json -d 'Print JSON'
complete -c boxup -n '__boxup_in items restore' -l yes -d 'Confirm without typing replace'

complete -c boxup -n '__boxup_in mount; and not __boxup_is mount' -a '(__fish_complete_directories)'
complete -c boxup -n '__boxup_is umount' -a '(__fish_complete_directories)'
complete -c boxup -n '__boxup_in diff' -l json -d 'Print JSON'
complete -c boxup -n '__boxup_in prune' -l dry-run -d 'Show what would be pruned'
complete -c boxup -n '__boxup_in check' -l verify-data -d 'Verify all archived data'

complete -c boxup -n '__boxup_in rehearse' -l sample -r -d 'Number of files to restore'
complete -c boxup -n '__boxup_in rehearse' -l max-bytes -r -d 'Upper bound of restored bytes'
complete -c boxup -n '__boxup_in rehearse' -l json -d 'Print JSON'

complete -c boxup -n '__boxup_is index' -a refresh -d 'Refresh from the repository'
complete -c boxup -n '__boxup_is index' -a compact -d 'Compact the local index offline'
complete -c boxup -n '__boxup_is config' -a 'validate browse-descriptor'
complete -c boxup -n '__boxup_in config validate; or __boxup_in config browse-descriptor' -l system-profile -r -F
complete -c boxup -n '__boxup_is key' -a export
complete -c boxup -n '__boxup_in key export' -l to -r -F

complete -c boxup -n '__boxup_is audit' -a docker -d 'Audit Docker containers and mounts'
complete -c boxup -n '__boxup_is audit' -a sources -d 'Compare backup sources with the mount table'
complete -c boxup -n '__boxup_in audit docker; or __boxup_in audit sources' -l json -d 'Print JSON'
complete -c boxup -n '__boxup_in audit docker' -l running -d 'Only running containers'

complete -c boxup -n '__boxup_is recovery' -a bundle -d 'Encrypted recovery bundles'
complete -c boxup -n '__boxup_is recovery bundle' -a create -d 'Create an encrypted recovery bundle'
complete -c boxup -n '__boxup_is recovery bundle' -a verify -d 'Decrypt and check a bundle'
complete -c boxup -n '__boxup_is recovery bundle' -a status -d 'Show the recorded bundle'
complete -c boxup -n '__boxup_in recovery bundle create' -l recipients-file -r -F -d 'File with public recipients'
complete -c boxup -n '__boxup_in recovery bundle create' -l out -r -F -d 'New bundle path'
complete -c boxup -n '__boxup_in recovery bundle verify' -l identity -r -F -d 'Identity file that can decrypt the bundle'
complete -c boxup -n '__boxup_in recovery bundle verify; or __boxup_in recovery bundle status' -l json -d 'Print JSON'
complete -c boxup -n '__boxup_is recovery bundle verify' -F

complete -c boxup -n '__boxup_is packages' -a diff -d 'List packages a snapshot had that are missing here'
complete -c boxup -n '__boxup_in packages diff' -l json -d 'Print JSON'
complete -c boxup -n '__boxup_in packages diff' -l write -d 'Write a package script for review'
