_boxup_completion() {
    local cur previous word index command nested subnested skip commands value_options
    cur=${COMP_WORDS[COMP_CWORD]}
    previous=
    if (( COMP_CWORD > 0 )); then
        previous=${COMP_WORDS[COMP_CWORD-1]}
    fi
    commands='setup automation init backup status ui snapshots ls search versions restore restores items mount umount diff prune check rehearse index config key audit doctor recovery packages help'
    value_options=' --config --browse-config --to --out --identity --recipients-file --system-profile --offset --limit --sample --max-bytes --from-home '

    case "$previous" in
        --config|--browse-config|--to|--out|--identity|--recipients-file|--system-profile)
            COMPREPLY=( $(compgen -f -- "$cur") )
            return
            ;;
        --offset|--limit|--sample|--max-bytes|--from-home)
            return
            ;;
    esac

    command=
    nested=
    subnested=
    skip=
    for ((index=1; index<COMP_CWORD; index++)); do
        word=${COMP_WORDS[index]}
        if [[ -n $skip ]]; then
            skip=
            continue
        fi
        if [[ $value_options == *" $word "* ]]; then
            skip=1
            continue
        fi
        if [[ $word == -* ]]; then
            continue
        fi
        if [[ -z $command ]]; then
            if [[ " $commands " == *" $word "* ]]; then
                command=$word
            fi
        elif [[ -z $nested ]]; then
            nested=$word
        elif [[ -z $subnested ]]; then
            subnested=$word
        fi
    done

    case "$command" in
        '')
            COMPREPLY=( $(compgen -W "--config --browse-config --help --version $commands" -- "$cur") )
            ;;
        automation)
            if [[ -z $nested ]]; then
                COMPREPLY=( $(compgen -W 'enable disable status --help' -- "$cur") )
            elif [[ $nested == status ]]; then
                COMPREPLY=( $(compgen -W '--json --help' -- "$cur") )
            else
                COMPREPLY=( $(compgen -W '--help' -- "$cur") )
            fi
            ;;
        backup)
            COMPREPLY=( $(compgen -W 'run --help' -- "$cur") )
            ;;
        status|doctor)
            COMPREPLY=( $(compgen -W '--json --help' -- "$cur") )
            ;;
        ui)
            case "$nested" in
                browse) COMPREPLY=( $(compgen -W '--offset --limit --compare --help' -- "$cur") ) ;;
                search) COMPREPLY=( $(compgen -W '--all-snapshots --offset --limit --help' -- "$cur") ) ;;
                status|snapshots|versions|items) COMPREPLY=( $(compgen -W '--help' -- "$cur") ) ;;
                *) COMPREPLY=( $(compgen -W 'status snapshots browse search versions items --help' -- "$cur") ) ;;
            esac
            ;;
        snapshots|ls)
            COMPREPLY=( $(compgen -W '--json --live --help' -- "$cur") )
            ;;
        search)
            COMPREPLY=( $(compgen -W '--all-snapshots --json --help' -- "$cur") )
            ;;
        versions)
            if [[ $cur == -* ]]; then
                COMPREPLY=( $(compgen -W '--json --help' -- "$cur") )
            else
                COMPREPLY=( $(compgen -f -- "$cur") )
            fi
            ;;
        restore)
            if [[ $cur == -* || -z $nested ]]; then
                COMPREPLY=( $(compgen -W '--to --in-place --yes --from-home --overwrite --sudo --help' -- "$cur") )
            else
                COMPREPLY=( $(compgen -f -- "$cur") )
            fi
            ;;
        restores)
            if [[ $nested == undo || $nested == redo || $nested == discard ]]; then
                COMPREPLY=( $(compgen -W '--json --help' -- "$cur") )
            else
                COMPREPLY=( $(compgen -W 'undo redo discard --json --help' -- "$cur") )
            fi
            ;;
        items)
            case "$nested" in
                list|plan) COMPREPLY=( $(compgen -W '--json --help' -- "$cur") ) ;;
                restore) COMPREPLY=( $(compgen -W '--yes --json --help' -- "$cur") ) ;;
                *) COMPREPLY=( $(compgen -W 'list plan restore --help' -- "$cur") ) ;;
            esac
            ;;
        mount|umount)
            if [[ $cur == -* ]]; then
                COMPREPLY=( $(compgen -W '--help' -- "$cur") )
            elif [[ $command == umount || -n $nested ]]; then
                COMPREPLY=( $(compgen -d -- "$cur") )
            fi
            ;;
        diff)
            COMPREPLY=( $(compgen -W '--json --help' -- "$cur") )
            ;;
        prune)
            COMPREPLY=( $(compgen -W '--dry-run --help' -- "$cur") )
            ;;
        check)
            COMPREPLY=( $(compgen -W '--verify-data --help' -- "$cur") )
            ;;
        rehearse)
            COMPREPLY=( $(compgen -W '--sample --max-bytes --json --help' -- "$cur") )
            ;;
        index)
            COMPREPLY=( $(compgen -W 'refresh compact --help' -- "$cur") )
            ;;
        config)
            if [[ $nested == validate || $nested == browse-descriptor ]]; then
                COMPREPLY=( $(compgen -W '--system-profile --help' -- "$cur") )
            else
                COMPREPLY=( $(compgen -W 'validate browse-descriptor --help' -- "$cur") )
            fi
            ;;
        key)
            if [[ $nested == export ]]; then
                COMPREPLY=( $(compgen -W '--to --help' -- "$cur") )
            else
                COMPREPLY=( $(compgen -W 'export --help' -- "$cur") )
            fi
            ;;
        audit)
            case "$nested" in
                docker) COMPREPLY=( $(compgen -W '--json --running --help' -- "$cur") ) ;;
                sources) COMPREPLY=( $(compgen -W '--json --help' -- "$cur") ) ;;
                *) COMPREPLY=( $(compgen -W 'docker sources --help' -- "$cur") ) ;;
            esac
            ;;
        recovery)
            if [[ $nested != bundle ]]; then
                COMPREPLY=( $(compgen -W 'bundle --help' -- "$cur") )
                return
            fi
            case "$subnested" in
                create) COMPREPLY=( $(compgen -W '--recipients-file --out --help' -- "$cur") ) ;;
                verify)
                    if [[ $cur == -* ]]; then
                        COMPREPLY=( $(compgen -W '--identity --json --help' -- "$cur") )
                    else
                        COMPREPLY=( $(compgen -f -- "$cur") )
                    fi
                    ;;
                status) COMPREPLY=( $(compgen -W '--json --help' -- "$cur") ) ;;
                *) COMPREPLY=( $(compgen -W 'create verify status --help' -- "$cur") ) ;;
            esac
            ;;
        packages)
            if [[ $nested == diff ]]; then
                COMPREPLY=( $(compgen -W '--json --write --help' -- "$cur") )
            else
                COMPREPLY=( $(compgen -W 'diff --help' -- "$cur") )
            fi
            ;;
        help)
            COMPREPLY=( $(compgen -W "$commands" -- "$cur") )
            ;;
        *)
            COMPREPLY=( $(compgen -W '--help' -- "$cur") )
            ;;
    esac
}

complete -F _boxup_completion boxup
