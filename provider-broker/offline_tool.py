"""Closed offline Python wire validators, not tool admission or execution authority.

Unregistered: trusted profile selection and Runtime's sealed tool-result fence
must be reviewed before Channel may call these helpers.
"""
from protocol import (
    exact,
    identifier,
    require,
    tool_request_id as request_id,
    validate_tool_result as validate_result,
    validate_tool_submission as validate_submission,
)

NAME='orkestr_offline_python'


def advertisement():
    return {'type':'function','name':NAME,
        'description':'Run bounded offline Python without host files or network.',
        'inputSchema':{'type':'object','properties':{'source':{'type':'string',
            'maxLength':32768}},'required':['source'],'additionalProperties':False}}


def validate_call(frame, native, turn):
    exact(frame,('id','method','params'))
    require(request_id(frame['id']) and frame['method']=='item/tool/call')
    params=frame['params']
    require(isinstance(params,dict))
    fields=('arguments','callId','threadId','turnId','tool')
    exact(params,fields+(('namespace',) if 'namespace' in params else ()))
    require(params.get('namespace') is None and params['tool']==NAME)
    require(identifier(native) and identifier(turn))
    require(params['threadId']==native and params['turnId']==turn)
    require(identifier(params['callId']) and len(params['callId'].encode())<=128)
    exact(params['arguments'],('source',))
    source=params['arguments']['source']
    require(isinstance(source,str) and 0<len(source.encode())<=32768 and '\0' not in source)
    # Return no fabricated grant and no mutable alias into the provider input.
    return {'id':frame['id'],'method':'item/tool/call','params':{
        'arguments':{'source':source},'callId':params['callId'],
        'threadId':native,'turnId':turn,'tool':NAME}}
