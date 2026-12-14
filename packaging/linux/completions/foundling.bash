# bash completion for foundling
_foundling() {
    local cur prev sub="" i
    COMPREPLY=()
    cur="${COMP_WORDS[COMP_CWORD]}"
    prev="${COMP_WORDS[COMP_CWORD-1]:-}"
    for ((i=1; i<COMP_CWORD; i++)); do
        case "${COMP_WORDS[i]}" in
            devices|health|info|scan|image|unprotect|recover|repair-video|completions|man) sub="${COMP_WORDS[i]}"; break ;;
        esac
    done
    if [[ -z "$sub" ]]; then
        if [[ "$cur" == -* ]]; then
            COMPREPLY=( $(compgen -W "-v --verbose -q --quiet --log-file -h --help -V --version --gui --cli" -- "$cur") )
        else
            COMPREPLY=( $(compgen -W "devices health info scan image unprotect recover repair-video completions man" -- "$cur") )
        fi
        return 0
    fi
    case "$sub" in
        devices)
            if [[ "$cur" == -* ]]; then
                COMPREPLY=( $(compgen -W "--json -v --verbose -q --quiet --log-file -h --help -V --version -h --help" -- "$cur") )
            else
                COMPREPLY=( $(compgen -f -- "$cur") )
            fi ;;
        health)
            if [[ "$cur" == -* ]]; then
                COMPREPLY=( $(compgen -W "--json -v --verbose -q --quiet --log-file -h --help -V --version -h --help" -- "$cur") )
            else
                COMPREPLY=( $(compgen -f -- "$cur") )
            fi ;;
        info)
            if [[ "$cur" == -* ]]; then
                COMPREPLY=( $(compgen -W "--mapfile --deep-search --json -v --verbose -q --quiet --log-file -h --help -V --version -h --help" -- "$cur") )
            else
                COMPREPLY=( $(compgen -f -- "$cur") )
            fi ;;
        scan)
            if [[ "$cur" == -* ]]; then
                COMPREPLY=( $(compgen -W "--mapfile --deep-search --no-orphans --volume --image-to --what --media --format-took --used-since --symptom --no-questions --anyway --carve --no-carve --allow-mounted --no-protect --trim-off-system-wide -y --yes --key --veracrypt --pim --all --only --exclude --match --exclude-path --min-size --max-size --since --until --only-intact --save-scan --checkpoint --resume --json -v --verbose -q --quiet --log-file -h --help -V --version -h --help" -- "$cur") )
            else
                COMPREPLY=( $(compgen -f -- "$cur") )
            fi ;;
        image)
            if [[ "$cur" == -* ]]; then
                COMPREPLY=( $(compgen -W "--map --no-scrape --retries --allow-mounted --no-protect --trim-off-system-wide -y --yes --json -v --verbose -q --quiet --log-file -h --help -V --version -h --help" -- "$cur") )
            else
                COMPREPLY=( $(compgen -f -- "$cur") )
            fi ;;
        unprotect)
            if [[ "$cur" == -* ]]; then
                COMPREPLY=( $(compgen -W "--json -v --verbose -q --quiet --log-file -h --help -V --version -h --help" -- "$cur") )
            else
                COMPREPLY=( $(compgen -f -- "$cur") )
            fi ;;
        recover)
            if [[ "$cur" == -* ]]; then
                COMPREPLY=( $(compgen -W "--mapfile --deep-search --no-orphans --volume --image-to --what --media --format-took --used-since --symptom --no-questions --anyway --carve --no-carve --allow-mounted --no-protect --trim-off-system-wide -y --yes --key --veracrypt --pim -o --to --all --only --exclude --match --exclude-path --min-size --max-size --since --until --only-intact --include-overwritten --from-scan --dedup --dry-run --json -v --verbose -q --quiet --log-file -h --help -V --version -h --help" -- "$cur") )
            else
                COMPREPLY=( $(compgen -f -- "$cur") )
            fi ;;
        repair-video)
            if [[ "$cur" == -* ]]; then
                COMPREPLY=( $(compgen -W "-r --reference --allow-same-drive --json -v --verbose -q --quiet --log-file -h --help -V --version -h --help" -- "$cur") )
            else
                COMPREPLY=( $(compgen -f -- "$cur") )
            fi ;;
        completions)
            if [[ "$cur" != -* ]]; then COMPREPLY=( $(compgen -W "bash zsh fish powershell" -- "$cur") ); return 0; fi
            if [[ "$cur" == -* ]]; then
                COMPREPLY=( $(compgen -W "-v --verbose -q --quiet --log-file -h --help -V --version -h --help" -- "$cur") )
            else
                COMPREPLY=( $(compgen -f -- "$cur") )
            fi ;;
        man)
            if [[ "$cur" == -* ]]; then
                COMPREPLY=( $(compgen -W "-v --verbose -q --quiet --log-file -h --help -V --version -h --help" -- "$cur") )
            else
                COMPREPLY=( $(compgen -f -- "$cur") )
            fi ;;
    esac
}
complete -F _foundling foundling
