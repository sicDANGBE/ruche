# Autocomplétion de ruche pour bash, écrite par `ruche completion bash`.
_ruche() {
    local sudo='' word='' cut='' i
    # `sudo ruche …` : la complétion de sudo appelle celle-ci.
    [[ "${FUNCNAME[*]}" == *sudo* ]] && sudo=1
    # bash coupe `--option=valeur` en trois mots : on les recolle.
    local -a words=()
    local cword=0
    for ((i = 0; i < ${#COMP_WORDS[@]}; i++)); do
        word=${COMP_WORDS[i]}
        # Le mot en cours s'arrête au curseur.
        ((i == COMP_CWORD)) && [[ $word != = ]] && word=$2
        if ((${#words[@]})) && [[ ${words[-1]} == --* ]] &&
            [[ $word == = || ${words[-1]} == *= ]] &&
            [[ ${COMP_WORDS[i]} == = || ${COMP_WORDS[i - 1]} == = ]]; then
            words[-1]+=$word
        else
            words+=("$word")
        fi
        ((i == COMP_CWORD)) && cword=$((${#words[@]} - 1))
    done
    word=${words[cword]}
    [[ $word == --*=* ]] && cut=${word%%=*}=

    local -a all=() names=()
    mapfile -t all < <(
        _CLAP_IFS=$'\n' _CLAP_COMPLETE_INDEX=$cword \
            RUCHE_COMPLETE=bash RUCHE_COMPLETE_SUDO=$sudo \
            ruche -- "${words[@]}" 2>/dev/null
    )
    all=("${all[@]#"$cut"}")
    # Tant qu'aucun tiret n'est tapé, les options ne cachent pas les noms.
    if [[ -z $word ]]; then
        for i in "${all[@]}"; do
            [[ $i == -* ]] || names+=("$i")
        done
        ((${#names[@]})) && all=("${names[@]}")
    fi
    COMPREPLY=("${all[@]}")
    [[ ${COMPREPLY[0]-} == *[=/] ]] && compopt -o nospace 2>/dev/null
    return 0
}
# Sans repli sur les fichiers : `ruche <Tab>` ne propose jamais un dossier.
complete -o nosort -F _ruche ruche 2>/dev/null || complete -F _ruche ruche
